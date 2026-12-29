//! What the window says, in the person's language.
//!
//! The service may be started by D-Bus activation with a bare environment, and
//! its other clients may run under another locale, so nothing translated
//! crosses the bus: the service publishes kinds and tags, and these functions
//! turn them into sentences.

use nd_service::wire::{self, Refusal, StatusKind};

use crate::{tr, tr_n};

/// The status line under the window title; a kind this build has no sentence
/// for is shown as its tag. `castable` counts the receivers found that can be
/// shared to.
pub(super) fn describe_status(
    status: &wire::Status,
    session: &wire::Session,
    castable: usize,
) -> String {
    match status.kind() {
        Some(StatusKind::Searching) => tr!("Searching…"),
        Some(StatusKind::Found) if castable > 0 => {
            tr_n!("{} receiver found", "{} receivers found", castable)
                .replace("{}", &castable.to_string())
        }
        Some(StatusKind::Found | StatusKind::Empty) => tr!("No receivers found"),
        Some(StatusKind::DiscoveryOff) => tr!("Automatic discovery is off"),
        Some(StatusKind::Connecting) => format!("{} · {}", status.display_name, tr!("Connecting…")),
        Some(StatusKind::Stopping) => tr!("Stopping…"),
        Some(StatusKind::Sending) => tr!("Sending files…"),
        Some(StatusKind::NdiRuntimeMissing) => tr!("NDI runtime required"),
        Some(StatusKind::Error) => tr!("Sharing failed"),
        Some(StatusKind::Streaming) => {
            let line = if session.width > 0 {
                format!(
                    "{} · {} × {} · {} FPS",
                    status.display_name, session.width, session.height, session.fps
                )
            } else {
                format!("{} · {}", status.display_name, tr!("Connected"))
            };
            with_shortfall(line, status)
        }
        Some(StatusKind::Idle) | None => status.kind.clone(),
    }
}

/// `line` about the running session, with what the receiver leaves out of it.
pub(super) fn with_shortfall(line: String, status: &wire::Status) -> String {
    if status.is(StatusKind::Streaming) && status.detail == wire::WITHOUT_SOUND {
        format!("{line} · {}", tr!("No sound"))
    } else {
        line
    }
}

/// How a failure to save the preferences begins.
pub(super) const SAVE_FAILED: &str = "could not save settings";

/// A refusal from the service, in the person's language. The service sends a
/// tag for the cases it knows and the underlying message for the rest.
pub(super) fn describe_refusal(reason: &str) -> String {
    if reason.is_empty() {
        return String::new();
    }
    known_refusal(reason)
        .unwrap_or_else(|| tr!("Sharing could not be completed. Open Details to see why."))
}

/// [`describe_refusal`] for the banner, which cuts a text past three lines in a
/// narrow window: the long explanation is left to its Details.
pub(super) fn banner_refusal(reason: &str) -> String {
    match Refusal::of(reason) {
        Some(Refusal::IdentityChanged) => {
            tr!("This receiver may not be the device used before. Open Details.")
        }
        Some(Refusal::SettingsUnreadable) => tr!(
            "The settings file could not be read, so nothing was shared. Open Details to see why."
        ),
        _ => describe_refusal(reason),
    }
}

/// The sentence for a refusal this build recognizes.
pub(super) fn known_refusal(reason: &str) -> Option<String> {
    if reason.contains(wire::SOUND_CARD) {
        return Some(tr!(
            "Could not prepare the BigNetScreen sound output. Check the Sound option and try again."
        ));
    }
    if reason.starts_with(SAVE_FAILED) {
        return Some(tr!("Could not save settings"));
    }
    let sentence = match Refusal::of(reason)? {
        Refusal::UnknownReceiver => {
            tr!("That device is no longer available. Search for devices and pick it again.")
        }
        Refusal::NotCastable => {
            tr!("This device can be found on the network, but BigNetScreen cannot share to it.")
        }
        Refusal::NdiUnavailable => {
            tr!("NDI support could not be loaded. Reinstall BigNetScreen to restore it.")
        }
        Refusal::NdiCpuUnsupported => tr!(
            "The NDI runtime does not support this processor, so installing it again will not help."
        ),
        Refusal::WebRtcUnavailable => tr!(
            "Sharing with a web browser needs GStreamer's WebRTC plugins, which this system \
             does not have."
        ),
        Refusal::StreamRunning => tr!("A stream is already running"),
        Refusal::IdentityChanged => tr!(
            "This receiver did not prove it is the same device used before, so the screen was \
             not sent. Someone on the network may be impersonating it. If you replaced or reset \
             the device, choose Trust again on its row. A speaker group can also cause this, when \
             another of its speakers answers."
        ),
        Refusal::IdentityUnanswered => {
            tr!("The receiver did not answer in time, so the screen was not sent. Try again.")
        }
        // The window asks for none of the others, or shows them apart.
        Refusal::SettingsUnreadable
        | Refusal::StoppedReading
        | Refusal::NoPlayerControls
        | Refusal::NotThePlayer
        | Refusal::NothingPlaying
        | Refusal::ScreenNeedsWindow => return None,
    };
    Some(sentence)
}

/// Turns a provider's untranslated error into something a person can act on.
pub(super) fn friendly_reason(provider: &str, reason: &str) -> String {
    if provider == nd_core::provider::id::WFD_P2P {
        if nd_core::is_sandboxed() {
            return tr!(
                "Miracast (Wi-Fi Direct) does not work in the Flatpak build (it needs the system \
                 NetworkManager)"
            );
        }
        // Checked before the Wi-Fi Direct case: a computer with no Wi-Fi
        // adapter has no card to blame.
        if reason.contains(wire::NO_WIFI_ADAPTER) {
            return tr!(
                "Miracast (Wi-Fi Direct) needs a Wi-Fi adapter, and this computer has none. \
                 Casting over the network still works."
            );
        }
        if reason.contains(wire::NO_P2P_DEVICE) {
            return tr!(
                "Miracast (Wi-Fi Direct) unavailable: this Wi-Fi card does not support Wi-Fi Direct"
            );
        }
        return tr!(
            "Miracast (Wi-Fi Direct) is unavailable. Check that Wi-Fi is enabled, or share with a \
             web browser."
        );
    }
    if provider == nd_core::provider::id::MDNS || provider == nd_core::provider::id::DLNA {
        return tr!("Local network discovery is unavailable. Check your network connection.");
    }
    tr!("Device discovery is unavailable. Open Discovery details to see why.")
}

/// The language the texts are in, as HTML writes it: the loaded catalog's, or
/// the source's.
fn catalog_language() -> String {
    // The empty message is the catalog's header.
    gettextrs::gettext("")
        .lines()
        .find_map(|line| line.strip_prefix("Language: "))
        .map_or_else(|| "en".to_string(), |language| language.replace('_', "-"))
}

/// What the web page says, in the application's language.
pub(super) fn web_page_text() -> Vec<(String, String)> {
    [
        ("lang", catalog_language()),
        (
            "prompt",
            tr!("Enter the PIN shown on the computer that is sharing."),
        ),
        ("join", tr!("Watch")),
        (
            "wrong_pin",
            tr!("That PIN is not right. Check the computer's screen."),
        ),
        (
            "locked",
            tr!("Too many attempts. Wait a while and try again."),
        ),
        ("connecting", tr!("Connecting…")),
        (
            "failed",
            tr!("Could not connect. Make sure both devices are on the same network."),
        ),
        ("ended", tr!("The sharing has ended.")),
        (
            "fullscreen_hint",
            tr!("Tap or click the picture for full screen."),
        ),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(kind: &str) -> wire::Status {
        wire::Status {
            kind: kind.into(),
            ..wire::Status::of(StatusKind::Idle)
        }
    }

    #[test]
    fn page_keys_match_service() {
        // The service reads each text by key and keeps its English one for a
        // key it does not know, so a misspelt key would show up only as an
        // untranslated page.
        let marked: Vec<(String, String)> = web_page_text()
            .into_iter()
            .map(|(key, _)| (key.clone(), format!("[{key}]")))
            .collect();
        let page = nd_service::web_page_text(String::new(), &marked);
        for text in [
            &page.lang,
            &page.prompt,
            &page.join,
            &page.wrong_pin,
            &page.locked,
            &page.connecting,
            &page.failed,
            &page.ended,
            &page.fullscreen_hint,
        ] {
            assert!(text.starts_with('['), "{text}");
        }
    }

    #[test]
    fn unknown_shape_is_shown() {
        // A newer service could publish a kind this build has no sentence for.
        // Printing the tag beats an empty subtitle that says nothing is wrong.
        let unknown = describe_status(&status("something-new"), &wire::Session::idle(), 0);
        assert_eq!(unknown, "something-new");
    }

    #[test]
    fn found_counts_receivers_to_share_to() {
        let found = wire::Status::found(4);
        let idle = wire::Session::idle();
        assert_eq!(
            describe_status(&found, &idle, 2),
            tr_n!("{} receiver found", "{} receivers found", 2_usize).replace("{}", "2")
        );
        assert_eq!(
            describe_status(&found, &idle, 0),
            tr!("No receivers found"),
            "receivers that can only be listed"
        );
    }

    #[test]
    fn negotiated_mode_shown_when_known() {
        let mut session = wire::Session::idle();
        session.id = "x".into();
        let mut streaming = status("streaming");
        streaming.display_name = "TV".into();
        assert!(!describe_status(&streaming, &session, 1).contains('×'));

        session.width = 1280;
        session.height = 720;
        session.fps = 60;
        let described = describe_status(&streaming, &session, 1);
        assert!(described.contains("1280 × 720"), "{described}");

        streaming.detail = wire::WITHOUT_SOUND.into();
        let silent = describe_status(&streaming, &session, 1);
        assert_eq!(silent, format!("{described} · {}", tr!("No sound")));
    }

    #[test]
    fn wrapped_refusal_reads_as_sentence() {
        // zbus prefixes the reason with the error name; the tag is at the end.
        let wrapped = "br.com.biglinux.BigNetScreen1.Error.UnknownReceiver: unknown-receiver";
        assert_eq!(
            describe_refusal(wrapped),
            tr!("That device is no longer available. Search for devices and pick it again.")
        );
        assert_eq!(
            describe_refusal("something odd"),
            tr!("Sharing could not be completed. Open Details to see why.")
        );
        assert!(describe_refusal("").is_empty());
    }

    #[test]
    fn banner_leaves_long_refusal_to_details() {
        let refused = format!("protocol: changed: {}", Refusal::IdentityChanged.text());
        assert_eq!(
            banner_refusal(&refused),
            tr!("This receiver may not be the device used before. Open Details.")
        );
        assert!(known_refusal(&refused).is_some_and(|text| text.contains("choose Trust again")));
        let running =
            "br.com.biglinux.BigNetScreen1.Error.StreamRunning: a stream is already running";
        assert_eq!(banner_refusal(running), tr!("A stream is already running"));
        let unread = format!(
            "/x/settings.conf: denied: {}",
            Refusal::SettingsUnreadable.text()
        );
        assert_eq!(
            banner_refusal(&unread),
            tr!(
                "The settings file could not be read, so nothing was shared. Open Details to see why."
            )
        );
    }
}
