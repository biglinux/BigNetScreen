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
//! A monitor capture asks the portal to persist its authorization and keeps
//! the returned restore token, so later casts start with no dialog. With
//! several logical monitors, where the compositor reports them, the portal
//! asks every time. The token lives in `$XDG_DATA_HOME/bignetscreen/restore-token-<kind>`,
//! private to the user.
//!
//! A capture the window did not ask for ([`Requester::Other`]) always goes
//! through the portal, with no token, so the desktop asks the person each time.
//!
//! - [`display_config`]: keeping the user's own screen out of the virtual monitor's way.
//! - [`kwin`]: the `zkde_screencast` backend.
//! - [`mutter`]: the `org.gnome.Mutter.ScreenCast` backend.
//! - `portal_start`: the portal's ScreenCast Start response, `pipewire-serial` included.

pub mod display_config;
pub mod kwin;
pub mod mutter;
mod portal_start;

use std::path::PathBuf;

use ashpd::desktop::screencast::{
    CursorMode, Screencast, SelectSourcesOptions, SourceType as PortalSourceType,
};
use ashpd::desktop::{PersistMode, ResponseError, Session};
use async_trait::async_trait;
use tokio::sync::Mutex;

use nd_core::capture::{CaptureBackend, CaptureSource, SourceType};
use nd_core::{NdError, Result};

pub use kwin::{KWinBackend, Screen};
pub use mutter::MutterBackend;

fn cap_err<E: std::fmt::Display>(e: E) -> NdError {
    NdError::Capture(e.to_string())
}

/// A dialog the person dismissed is no failure.
fn portal_err(err: ashpd::Error) -> NdError {
    match err {
        ashpd::Error::Response(ResponseError::Cancelled) => NdError::Cancelled,
        other => cap_err(other),
    }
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

/// Does a selection of this kind keep its authorisation between casts?
///
/// Sharing "the whole screen" of a single-screen desktop means the same screen
/// every time, so asking again on each cast is noise. Sharing "a window" is a
/// choice, and it is usually a different one: restoring it skipped the picker
/// and silently cast the window from the previous run. A screen among several
/// is a choice too, so a monitor is not restored when `monitors`, the count of
/// logical monitors the compositor reports, is more than one. Logical, because
/// that is what the picker lists: a mirrored projector is one screen to choose.
/// An unknown count keeps restoring.
fn restores_selection(source_type: SourceType, monitors: Option<usize>) -> bool {
    match source_type {
        SourceType::Monitor => monitors.is_none_or(|count| count < 2),
        SourceType::Virtual => true,
        SourceType::Window => false,
    }
}

/// How many logical monitors the desktop has, where the compositor says:
/// Mutter's display configuration on GNOME. `None` elsewhere, and inside
/// Flatpak, whose bus filter hides that interface.
async fn monitor_count() -> Option<usize> {
    let conn = zbus::Connection::session().await.ok()?;
    display_config::logical_monitor_count(&conn).await
}

/// Where the restore token for a given source kind lives.
///
/// The kind is part of the file name on purpose. A token belongs to the
/// selection that produced it, and handing a window's token to a screen
/// request would restore that window instead.
fn restore_token_path(source_type: SourceType) -> Option<PathBuf> {
    let dir = nd_core::persistence::app_dir(nd_core::persistence::BaseDir::Data)?;
    Some(dir.join(format!("restore-token-{}", source_type.as_str())))
}

fn load_restore_token(source_type: SourceType) -> Option<String> {
    let path = restore_token_path(source_type)?;
    let token = std::fs::read_to_string(path).ok()?;
    let token = token.trim().to_string();
    (!token.is_empty()).then_some(token)
}

fn store_restore_token(source_type: SourceType, token: &str) {
    let Some(path) = restore_token_path(source_type) else {
        return;
    };
    if let Err(err) = nd_core::persistence::write_private(&path, token.as_bytes()) {
        tracing::warn!(%err, "could not save the restore token");
        return;
    }
    tracing::debug!("restore token saved");
}

/// Discards the token (the portal rejected it, or the user revoked permission).
fn clear_restore_token(source_type: SourceType) {
    if let Some(path) = restore_token_path(source_type) {
        let _ = std::fs::remove_file(path);
    }
}

/// What `SelectSources` asks for: one source of `source_type`, persisted only
/// when `restorable` (see [`restores_selection`]), restoring `token` when there
/// is one.
fn selection_options(
    source_type: SourceType,
    cursor_mode: CursorMode,
    restorable: bool,
    token: Option<&str>,
) -> SelectSourcesOptions {
    let portal_type = match source_type {
        SourceType::Monitor => PortalSourceType::MONITOR,
        SourceType::Window => PortalSourceType::WINDOW,
        SourceType::Virtual => PortalSourceType::VIRTUAL,
    };
    let options = SelectSourcesOptions::default()
        .set_cursor_mode(cursor_mode)
        .set_sources(portal_type)
        .set_multiple(false)
        .set_persist_mode(if restorable {
            PersistMode::ExplicitlyRevoked
        } else {
            PersistMode::DoNot
        });
    match token {
        Some(token) => options.set_restore_token(token),
        None => options,
    }
}

/// Capture backend through xdg-desktop-portal (`ashpd`).
pub struct PortalBackend {
    session: Mutex<Option<std::sync::Arc<Session<Screencast>>>>,
    /// Whether a selection may be persisted and restored with a token. Off,
    /// no token is read, asked for or written.
    remembers_selection: bool,
}

impl PortalBackend {
    pub fn new() -> Self {
        Self {
            session: Mutex::new(None),
            remembers_selection: true,
        }
    }

    /// A portal capture whose dialog appears on every start.
    pub fn asking_every_time() -> Self {
        Self {
            session: Mutex::new(None),
            remembers_selection: false,
        }
    }

    fn restorable(&self, source_type: SourceType, monitors: Option<usize>) -> bool {
        self.remembers_selection && restores_selection(source_type, monitors)
    }

    /// Starts what the person selects, or selected last time, and keeps the
    /// token that restores it.
    async fn start_selection(
        &self,
        proxy: &Screencast,
        session: &Session<Screencast>,
        source_type: SourceType,
        cursor_mode: CursorMode,
    ) -> Result<portal_start::StartedStream> {
        let monitors = match source_type {
            SourceType::Monitor if self.remembers_selection => monitor_count().await,
            SourceType::Monitor | SourceType::Virtual | SourceType::Window => None,
        };
        let restorable = self.restorable(source_type, monitors);
        let stored_token = restorable
            .then(|| load_restore_token(source_type))
            .flatten();
        let options = selection_options(
            source_type,
            cursor_mode,
            restorable,
            stored_token.as_deref(),
        );
        proxy
            .select_sources(session, options)
            .await
            .map_err(portal_err)?
            .response()
            .map_err(portal_err)?;

        // Start is read as its documented dictionary, pipewire-serial included.
        let streams = portal_start::start(proxy, session).await.inspect_err(|_| {
            // An expired or revoked token fails every later attempt too:
            // discarding it makes the next one ask for permission again.
            if stored_token.is_some() {
                tracing::info!("restore token rejected; discarding it");
                clear_restore_token(source_type);
            }
        })?;
        if restorable && let Some(token) = streams.restore_token.as_deref() {
            store_restore_token(source_type, token);
        }
        Ok(streams)
    }

    /// Opens a session and its stream. The session is recorded before
    /// anything can fail, so [`CaptureBackend::stop`] closes it.
    async fn open(&self, proxy: &Screencast, source_type: SourceType) -> Result<CaptureSource> {
        let session = proxy
            .create_session(Default::default())
            .await
            .map_err(cap_err)?;
        let session = std::sync::Arc::new(session);
        *self.session.lock().await = Some(session.clone());

        // The cursor has to come embedded in the video; if the portal does
        // not support that, carry on without it rather than failing the whole
        // session.
        let cursor_mode = match proxy.available_cursor_modes().await {
            Ok(modes) if modes.contains(CursorMode::EMBEDDED) => CursorMode::EMBEDDED,
            _ => CursorMode::HIDDEN,
        };
        let streams = self
            .start_selection(proxy, &session, source_type, cursor_mode)
            .await?;

        let pipewire_fd = proxy
            .open_pipe_wire_remote(&session, Default::default())
            .await
            .map_err(cap_err)?;

        tracing::info!(
            node_id = streams.node_id,
            pipewire_serial = ?streams.serial,
            size = ?streams.size,
            ?cursor_mode,
            "portal capture started"
        );
        Ok(CaptureSource {
            pipewire_fd: Some(pipewire_fd),
            node_id: streams.node_id,
            pipewire_serial: streams.serial,
            source_type,
            size: streams.size,
            // The portal fronts whatever compositor is there, and their
            // advertised buffer ranges are not all in front of us. The element
            // default stands; asking for more than a producer offers fails the
            // allocation rather than being clamped.
            min_buffers: None,
            media: None,
        })
    }
}

impl Default for PortalBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl CaptureBackend for PortalBackend {
    fn id(&self) -> &'static str {
        if self.remembers_selection {
            "portal"
        } else {
            "portal-asking"
        }
    }

    async fn is_available(&self) -> bool {
        Screencast::new().await.is_ok()
    }

    async fn supported_sources(&self) -> Vec<SourceType> {
        let Ok(proxy) = Screencast::new().await else {
            return Vec::new();
        };
        let Ok(types) = proxy.available_source_types().await else {
            // An old portal without the property: monitor is the guaranteed minimum.
            return vec![SourceType::Monitor];
        };
        let mut out = Vec::new();
        if types.contains(PortalSourceType::MONITOR) {
            out.push(SourceType::Monitor);
        }
        if types.contains(PortalSourceType::WINDOW) {
            out.push(SourceType::Window);
        }
        if types.contains(PortalSourceType::VIRTUAL) {
            out.push(SourceType::Virtual);
        }
        out
    }

    async fn start(&self, source_type: SourceType) -> Result<CaptureSource> {
        let proxy = Screencast::new().await.map_err(cap_err)?;

        // Asking for a type the portal does not support gets the session
        // closed with no explanation; checking first gives the user a useful
        // message.
        let supported = self.supported_sources().await;
        if !supported.contains(&source_type) {
            return Err(NdError::Unsupported(format!(
                "this desktop's portal does not offer {source_type:?} capture \
                 (available: {supported:?})"
            )));
        }

        // A session left open stays in the compositor until the app exits.
        self.stop().await?;
        let started = self.open(&proxy, source_type).await;
        if started.is_err()
            && let Err(err) = self.stop().await
        {
            tracing::warn!(%err, "the failed portal capture did not close");
        }
        started
    }

    async fn stop(&self) -> Result<()> {
        if let Some(session) = self.session.lock().await.take()
            && let Err(err) = session.close().await
        {
            // It may already have been closed by the compositor:
            // informational, and teardown must not fail over it.
            tracing::debug!(%err, "the portal session was already closed");
        }
        Ok(())
    }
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
        let kwin = KWinBackend::new();
        if kwin.is_available().await {
            tracing::info!(?screen, "screen: streaming it over zkde_screencast");
            kwin.set_screen(screen).await;
            return Box::new(kwin);
        }
    }

    Box::new(PortalBackend::new())
}

/// Mutter when it is on the bus, the portal otherwise.
async fn forced_mutter(size: (u32, u32), screen: Option<String>) -> Box<dyn CaptureBackend> {
    let backend = MutterWithPortalFallback::new();
    backend.mutter.set_virtual_size(size.0, size.1).await;
    backend.mutter.set_monitor_connector(screen).await;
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
    let backend = MutterWithPortalFallback::new();
    backend.mutter.set_virtual_size(size.0, size.1).await;
    if backend.mutter.is_available().await {
        tracing::info!("virtual monitor: trying Mutter directly (portal as fallback)");
        return Some(Box::new(backend));
    }

    let kwin = KWinBackend::new();
    kwin.set_virtual_size(size.0, size.1).await;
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

/// A shortcut for the common case (monitor capture).
pub async fn select_backend() -> Box<dyn CaptureBackend> {
    select_backend_for(SourceType::Monitor, None, None, Requester::Window).await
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
    fn only_a_screen_is_worth_restoring() {
        assert!(restores_selection(SourceType::Monitor, Some(1)));
        // Desktops that do not report a count keep the dialog-free restore.
        assert!(restores_selection(SourceType::Monitor, None));
        assert!(restores_selection(SourceType::Virtual, None));
        assert!(!restores_selection(SourceType::Window, Some(1)));
    }

    #[test]
    fn one_of_several_screens_asks() {
        // A laptop with an external monitor: the token from the first cast
        // skipped the portal's picker on every later one.
        assert!(!restores_selection(SourceType::Monitor, Some(2)));
        assert!(!restores_selection(SourceType::Monitor, Some(3)));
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

    #[test]
    fn dismissed_dialog_is_a_cancel() {
        let dismissed = ashpd::Error::Response(ResponseError::Cancelled);
        assert!(matches!(portal_err(dismissed), NdError::Cancelled));
        let failed = ashpd::Error::Response(ResponseError::Other);
        assert!(matches!(portal_err(failed), NdError::Capture(_)));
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
        let asking = PortalBackend::asking_every_time();
        for source_type in [SourceType::Monitor, SourceType::Virtual, SourceType::Window] {
            for monitors in [None, Some(1), Some(2)] {
                assert!(
                    !asking.restorable(source_type, monitors),
                    "{source_type:?} {monitors:?}"
                );
            }
        }
        assert!(PortalBackend::new().restorable(SourceType::Monitor, Some(1)));
    }

    #[test]
    fn unrestorable_selection_is_dropped() {
        let asked = |restorable, token| {
            let mode = CursorMode::EMBEDDED;
            format!(
                "{:?}",
                selection_options(SourceType::Window, mode, restorable, token)
            )
        };
        let once = asked(false, None);
        assert!(once.contains("persist_mode: Some(DoNot)"), "{once}");
        assert!(once.contains("restore_token: None"), "{once}");
        assert!(once.contains("multiple: Some(false)"), "{once}");
        let kept = asked(true, Some("token"));
        assert!(
            kept.contains("persist_mode: Some(ExplicitlyRevoked)"),
            "{kept}"
        );
        assert!(kept.contains("restore_token: Some(\"token\")"), "{kept}");
    }

    #[test]
    fn token_stays_with_its_source_kind() {
        // A shared token would make the portal restore a window session for
        // the next screen cast.
        let paths: Vec<_> = [SourceType::Monitor, SourceType::Virtual, SourceType::Window]
            .into_iter()
            .filter_map(restore_token_path)
            .collect();
        assert_eq!(paths.len(), 3, "every source kind needs somewhere to store");
        let unique: std::collections::HashSet<_> = paths.iter().collect();
        assert_eq!(unique.len(), paths.len(), "the paths must not collide");
    }

    #[test]
    fn restore_token_path_follows_xdg() {
        // Writes nothing; it only checks the path's shape.
        if let Some(path) = restore_token_path(SourceType::Monitor) {
            assert!(
                path.ends_with("bignetscreen/restore-token-monitor"),
                "{path:?}"
            );
        }
    }
}
