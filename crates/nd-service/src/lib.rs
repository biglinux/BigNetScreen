//! The session service, which holds a share so that it outlives the window.
//!
//! The window, `bignetscreenctl` and other programs ask it for the same things
//! over D-Bus. Casts from anything but the window go through the desktop's
//! screen-sharing dialog every time.
//!
//! - [`engine`] is the state and the work: discovery, the running cast, the
//!   files being sent.
//! - `cast` runs one cast, from its capture to its end.
//! - [`awake`] keeps the computer from sleeping meanwhile.
//! - [`wire`] is what crosses D-Bus.
//! - [`dbus`] is the interface and its client proxy.
//! - `caller` tells the window's calls from every other program's.
//! - [`leaving`] decides when the service has nothing left to stay for.
//!
//! The service has no language: D-Bus may start it with a bare environment, and
//! each client has its own locale. It reports state and clients write the
//! sentences. The page a browser share serves is the exception, so the client
//! that starts the share passes its text already translated
//! ([`web_page_text`]).

pub mod awake;
mod caller;
mod cast;
pub mod dbus;
pub mod engine;
pub mod leaving;
pub mod wire;

/// What the window shows and sends, and how its playback goes.
pub use nd_chromecast::{file_server::MediaFile, media::MediaStatus};

/// The release, then in parentheses the build date that names the package.
pub const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("BIGNETSCREEN_BUILD_DATE"),
    ")"
);

/// The service's bus name. The bare application id is the window's, which GTK
/// claims on the session bus.
pub const BUS_NAME: &str = "br.com.biglinux.BigNetScreen.Service";
pub const OBJECT_PATH: &str = "/br/com/biglinux/BigNetScreen";

/// What the browser page says, by field name. A text the client leaves out
/// stays in the source language.
pub fn web_page_text(title: String, overrides: &[(String, String)]) -> nd_webrtc::PageText {
    // The texts arrive over D-Bus from any client; a sentence fits well
    // within this.
    const MAX_CHARS: usize = 400;
    let pick = |key: &str, fallback: &str| -> String {
        overrides
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.chars().take(MAX_CHARS).collect())
            .unwrap_or_else(|| fallback.to_string())
    };
    nd_webrtc::PageText {
        lang: pick("lang", "en"),
        title,
        prompt: pick(
            "prompt",
            "Enter the PIN shown on the computer that is sharing.",
        ),
        join: pick("join", "Watch"),
        wrong_pin: pick(
            "wrong_pin",
            "That PIN is not right. Check the computer's screen.",
        ),
        locked: pick("locked", "Too many attempts. Wait a while and try again."),
        connecting: pick("connecting", "Connecting…"),
        failed: pick(
            "failed",
            "Could not connect. Make sure both devices are on the same network.",
        ),
        ended: pick("ended", "The sharing has ended."),
        fullscreen_hint: pick(
            "fullscreen_hint",
            "Tap or click the picture for full screen.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supplied_page_text_overrides_source() {
        let text = web_page_text("Sala".into(), &[("join".into(), "Assistir".into())]);
        assert_eq!(text.title, "Sala");
        assert_eq!(text.join, "Assistir");
        assert_eq!(text.ended, "The sharing has ended.");

        // A client's text is cut to a sentence's length.
        let long = "a".repeat(1000);
        let text = web_page_text(String::new(), &[("prompt".into(), long)]);
        assert_eq!(text.prompt.chars().count(), 400);
    }
}
