//! Screen capture backends.
//!
//! - [`PortalBackend`]: `ashpd` / xdg-desktop-portal `ScreenCast`. The only
//!   viable path under Flatpak, and it works on any desktop.
//! - [`MutterBackend`]: `org.gnome.Mutter.ScreenCast` over D-Bus. Used for
//!   the virtual monitor on native GNOME, which the portal cannot size.
//! - [`KWinBackend`]: `zkde_screencast_unstable_v1` over Wayland, on KWin and
//!   big-compositor: existing screens without a portal dialog, and virtual
//!   screens at the chosen size, where the KDE portal makes every one
//!   1920x1080.
//!
//! [`select_backend_for`] chooses at runtime; `nd-service` starts and stops
//! the backend around each cast.
//!
//! Every backend hands over the PipeWire stream as a [`CaptureSource`]. The
//! portal's FD and its `pipewire-serial` travel together, and the serial, when
//! present, is the only target: a malformed one fails the capture rather than
//! falling back to a node id that PipeWire may have reused.
//!
//! A capture the window did not ask for ([`Requester::Other`]) always goes
//! through the portal, with no token, so the desktop asks the person each time.
//!
//! - [`display_config`]: keeping the user's own screen out of the virtual monitor's way.
//! - [`kwin`]: the `zkde_screencast` backend.
//! - [`mutter`]: the `org.gnome.Mutter.ScreenCast` backend.
//! - `portal`: the desktop portal's backend and the tokens that restore a selection.
//! - `portal_start`: the portal's ScreenCast Start response, `pipewire-serial` included.

pub mod display_config;
pub mod kwin;
pub mod mutter;
mod portal;
mod portal_start;

use async_trait::async_trait;

use nd_core::capture::{CaptureBackend, CaptureSource, SourceType};
use nd_core::{NdError, Result};

pub use kwin::{KWinBackend, Screen};
pub use mutter::MutterBackend;
pub use portal::PortalBackend;

fn cap_err<E: std::fmt::Display>(e: E) -> NdError {
    NdError::Capture(e.to_string())
}

/// Who asked for a capture, which decides whether the desktop asks the person.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Requester {
    /// BigNetScreen's own window, where the person picked the source, or a
    /// program the person ran to capture (the examples).
    Window,
    /// Any other program: the portal asks the person every time.
    Other,
}

/// A backend that tries Mutter and falls back to the portal when it fails.
///
/// `org.gnome.Mutter.ScreenCast` is a private GNOME API: it carries no
/// stability guarantee across versions and may start refusing external calls.
/// Being "available" on the bus does not mean `start()` will work, which is
/// why the fall back to the portal happens at the point of failure, not only
/// in the availability check.
struct MutterWithPortalFallback {
    mutter: MutterBackend,
    portal: PortalBackend,
    /// `true` once Mutter has failed: do not keep trying.
    fell_back: std::sync::atomic::AtomicBool,
}

impl MutterWithPortalFallback {
    fn new() -> Self {
        Self {
            mutter: MutterBackend::new(),
            portal: PortalBackend::new(),
            fell_back: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn using_portal(&self) -> bool {
        self.fell_back.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[async_trait]
impl CaptureBackend for MutterWithPortalFallback {
    fn id(&self) -> &'static str {
        if self.using_portal() {
            "portal"
        } else {
            "mutter"
        }
    }

    async fn is_available(&self) -> bool {
        self.mutter.is_available().await || self.portal.is_available().await
    }

    async fn supported_sources(&self) -> Vec<SourceType> {
        if self.using_portal() {
            self.portal.supported_sources().await
        } else {
            self.mutter.supported_sources().await
        }
    }

    async fn start(&self, source_type: SourceType) -> Result<CaptureSource> {
        if !self.using_portal() {
            match self.mutter.start(source_type).await {
                Ok(source) => return Ok(source),
                Err(err) => {
                    tracing::warn!(
                        %err,
                        "Mutter capture failed; falling back to the portal \
                         (Mutter's API is private and may have changed)"
                    );
                    self.fell_back
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        self.portal.start(source_type).await
    }

    async fn stop(&self) -> Result<()> {
        // Stopping both is safe: `stop` without `start` is a no-op on either side.
        if let Err(err) = self.mutter.stop().await {
            tracing::warn!(%err, "the Mutter capture did not close");
        }
        self.portal.stop().await
    }
}

/// Which way a capture may go, before asking what the desktop offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CapturePath {
    PortalAskingEveryTime,
    Portal,
    Mutter,
    /// The compositor when it streams this source, otherwise the portal.
    Desktop,
}

/// `forced` is the value of `BIGNETSCREEN_CAPTURE`. One nobody defined takes
/// the portal, which asks: it is never a reason to capture without asking.
fn capture_path(requester: Requester, forced: Option<&std::ffi::OsStr>) -> CapturePath {
    if requester == Requester::Other {
        return CapturePath::PortalAskingEveryTime;
    }
    let Some(forced) = forced else {
        return CapturePath::Desktop;
    };
    match forced.to_str() {
        Some("portal") => CapturePath::Portal,
        Some("mutter") => CapturePath::Mutter,
        _ => {
            tracing::warn!(
                ?forced,
                "unknown BIGNETSCREEN_CAPTURE value; using the portal"
            );
            CapturePath::Portal
        }
    }
}

/// Selects the capture backend that suits the environment and source type.
///
/// The portal is the default: it works on every desktop, it is mandatory under
/// Flatpak, and on GNOME it uses Mutter underneath anyway. A compositor that
/// grants `zkde_screencast` (big-compositor, KWin) streams an existing
/// screen directly, `screen` naming its connector, and the person is asked
/// nothing. A virtual monitor goes to the compositor whenever it can, since
/// no portal can size one. `BIGNETSCREEN_CAPTURE=portal` or `=mutter` forces
/// a path. Window capture is always the portal's.
///
/// A [`Requester::Other`] gets the portal asking every time, whatever the
/// desktop or `BIGNETSCREEN_CAPTURE`, and `screen` is ignored: the portal
/// cannot be told which screen.
pub async fn select_backend_for(
    source_type: SourceType,
    virtual_limit: Option<(u32, u32)>,
    screen: Option<String>,
    requester: Requester,
) -> Box<dyn CaptureBackend> {
    let forced = std::env::var_os("BIGNETSCREEN_CAPTURE");
    match capture_path(requester, forced.as_deref()) {
        CapturePath::PortalAskingEveryTime => {
            tracing::info!(
                "not asked by the window: capturing through the portal, which asks every time"
            );
            return Box::new(PortalBackend::asking_every_time());
        }
        CapturePath::Portal => return Box::new(PortalBackend::new()),
        CapturePath::Mutter => return forced_mutter(virtual_size(virtual_limit), screen).await,
        CapturePath::Desktop => {}
    }

    if source_type == SourceType::Virtual
        && let Some(backend) = virtual_monitor_backend(virtual_size(virtual_limit)).await
    {
        return backend;
    }

    if source_type == SourceType::Monitor {
        let mut kwin = KWinBackend::new();
        if kwin.is_available().await {
            tracing::info!(?screen, "screen: streaming it over zkde_screencast");
            kwin.screen = screen;
            return Box::new(kwin);
        }
    }

    Box::new(PortalBackend::new())
}

/// Mutter when it is on the bus, the portal otherwise.
async fn forced_mutter(size: (u32, u32), screen: Option<String>) -> Box<dyn CaptureBackend> {
    let mut backend = MutterWithPortalFallback::new();
    backend.mutter.virtual_size = size;
    backend.mutter.monitor_connector = screen;
    if backend.mutter.is_available().await {
        tracing::info!("capturing through Mutter (forced by BIGNETSCREEN_CAPTURE)");
        return Box::new(backend);
    }
    tracing::warn!(
        "BIGNETSCREEN_CAPTURE=mutter, but org.gnome.Mutter.ScreenCast \
         is not on the bus; using the portal"
    );
    Box::new(PortalBackend::new())
}

/// The compositor able to create a screen of `size`, if this one is.
async fn virtual_monitor_backend(size: (u32, u32)) -> Option<Box<dyn CaptureBackend>> {
    let mut backend = MutterWithPortalFallback::new();
    backend.mutter.virtual_size = size;
    if backend.mutter.is_available().await {
        tracing::info!("virtual monitor: trying Mutter directly (portal as fallback)");
        return Some(Box::new(backend));
    }

    let mut kwin = KWinBackend::new();
    kwin.virtual_size = size;
    if kwin.is_available().await {
        tracing::info!(
            width = size.0,
            height = size.1,
            "virtual monitor: asking the compositor over zkde_screencast"
        );
        return Some(Box::new(kwin));
    }
    None
}

/// The screens a capture can name, when the compositor streams them directly;
/// empty where the portal asks the person instead.
pub async fn screens() -> Vec<Screen> {
    if is_sandboxed() {
        return Vec::new();
    }
    tokio::task::spawn_blocking(kwin::screens)
        .await
        .ok()
        .and_then(|result| result.ok())
        .unwrap_or_default()
}

/// How big to make a virtual screen.
///
/// The person's preference, held down to what the protocol can actually carry.
/// Miracast tops out at 1920x1200 whatever the sink is, so a larger desktop is
/// not extra detail on the receiver: it is a `videoscale` on every frame and a
/// bigger screen to composite, for a picture that arrives the same size.
fn virtual_size(limit: Option<(u32, u32)>) -> (u32, u32) {
    let (width, height) = nd_core::settings::current().resolution_limit();
    match limit {
        Some((max_width, max_height)) if width > max_width || height > max_height => {
            tracing::info!(
                width,
                height,
                max_width,
                max_height,
                "the protocol cannot carry the chosen size; making the virtual screen smaller"
            );
            (width.min(max_width), height.min(max_height))
        }
        _ => (width, height),
    }
}

/// Are we running inside a Flatpak sandbox?
///
/// Inside the sandbox NetworkManager/firewalld do not exist: the app has to
/// degrade to "Chromecast only" and say so to the user.
pub fn is_sandboxed() -> bool {
    std::path::Path::new("/.flatpak-info").exists() || std::env::var_os("FLATPAK_ID").is_some()
}

/// Can a capture target this PipeWire object?
///
/// A present serial decides alone, and 0 never names a stream, so a malformed
/// one fails closed instead of falling back to the reusable node id. Without
/// a serial, node 0 (the PipeWire core) and `u32::MAX` (`SPA_ID_INVALID`) name
/// no stream either.
pub(crate) fn is_valid_pipewire_target(node_id: u32, serial: Option<u64>) -> bool {
    match serial {
        Some(serial) => serial != 0,
        None => node_id != 0 && node_id != u32::MAX,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bus of two: the connection the code under test gets, and the one
    /// that answers it with the objects `serve` adds.
    pub(crate) async fn stand_in_bus(
        serve: impl FnOnce(zbus::connection::Builder<'static>) -> zbus::connection::Builder<'static>,
    ) -> (zbus::Connection, zbus::Connection) {
        use zbus::connection::Builder;
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let service = Builder::unix_stream(theirs)
            .server(zbus::Guid::generate())
            .p2p();
        let client = Builder::unix_stream(ours).p2p();
        futures::try_join!(client.build(), serve(service).build()).unwrap()
    }

    #[test]
    fn capture_path_asks_unless_told() {
        use std::os::unix::ffi::OsStrExt;
        let path = |requester, value: Option<&[u8]>| {
            capture_path(requester, value.map(std::ffi::OsStr::from_bytes))
        };
        let window = Requester::Window;
        assert_eq!(path(window, None), CapturePath::Desktop);
        assert_eq!(path(window, Some(b"portal")), CapturePath::Portal);
        assert_eq!(path(window, Some(b"mutter")), CapturePath::Mutter);
        for unknown in [&b""[..], b"Mutter", b"\xff"] {
            assert_eq!(path(window, Some(unknown)), CapturePath::Portal);
        }
        for value in [None, Some(&b"mutter"[..])] {
            let asked = path(Requester::Other, value);
            assert_eq!(asked, CapturePath::PortalAskingEveryTime);
        }
    }

    #[tokio::test]
    async fn other_programs_get_tokenless_portal() {
        // On KWin the connector would pick that screen with no dialog.
        let backend = select_backend_for(
            SourceType::Monitor,
            None,
            Some("DP-1".into()),
            Requester::Other,
        )
        .await;
        assert_eq!(backend.id(), "portal-asking");
    }
}
