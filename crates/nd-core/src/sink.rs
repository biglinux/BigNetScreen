//! The sink (receiver) abstraction: the lifecycle of a cast session as a
//! state machine ([`SinkState`]) behind an async trait ([`Sink`]).

use std::mem::DropGuard;
use std::net::SocketAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use tokio::sync::watch;

use crate::capture::CaptureSource;
use crate::{NdError, Result};

/// The receiver's protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SinkKind {
    /// Local source published to NDI receivers.
    Ndi,
    /// Local source published to web browsers over WebRTC (WHEP).
    WebRtc,
    /// Google Chromecast (mDNS + Cast + HTTP).
    Chromecast,
    /// A DLNA/UPnP renderer: the televisions that predate Cast (SSDP +
    /// AVTransport + the same MPEG-TS over HTTP).
    Dlna,
    /// Apple AirPlay (mDNS). Discovered, but casting is out of scope.
    AirPlay,
    /// Wi-Fi Display over Wi-Fi Direct / P2P.
    WfdP2p,
    /// Wi-Fi Display over infrastructure (MICE, ordinary LAN).
    WfdMice,
    /// Fake sink for testing (`BIGNETSCREEN_DUMMY=1`).
    Dummy,
}

impl SinkKind {
    /// Cast and DLNA fetch from this computer, so they need an IP; Miracast is
    /// sent over the link its session opens.
    pub fn can_receive_files(self, address: &str) -> bool {
        match self {
            Self::Chromecast | Self::Dlna => address.parse::<std::net::IpAddr>().is_ok(),
            Self::WfdP2p | Self::WfdMice => true,
            _ => false,
        }
    }
    /// Whether streaming to this kind is implemented. The window lists the
    /// others with their button disabled.
    pub fn is_castable(self) -> bool {
        match self {
            SinkKind::Ndi
            | SinkKind::WebRtc
            | SinkKind::Chromecast
            | SinkKind::Dlna
            | SinkKind::WfdP2p
            | SinkKind::WfdMice => true,
            // AirPlay requires FairPlay/SAP; streaming is out of scope.
            SinkKind::AirPlay => false,
            SinkKind::Dummy => false,
        }
    }

    /// Whether a player can seek, pause and set the volume on this receiver.
    pub fn takes_player_controls(self) -> bool {
        matches!(self, SinkKind::Chromecast | SinkKind::Dlna)
    }

    /// The stable name of the kind, in logs and on the service's D-Bus
    /// interface.
    pub fn as_str(self) -> &'static str {
        match self {
            SinkKind::Chromecast => "chromecast",
            SinkKind::Dlna => "dlna",
            SinkKind::Ndi => "ndi",
            SinkKind::WebRtc => "webrtc",
            SinkKind::AirPlay => "airplay",
            SinkKind::WfdP2p => "wfd-p2p",
            SinkKind::WfdMice => "wfd-mice",
            SinkKind::Dummy => "dummy",
        }
    }
}

/// The possible states of a session. [`SinkState::Error`] is terminal, which
/// [`SinkStatus::set`] enforces: a later `Disconnected` must not hide the
/// cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SinkState {
    /// Idle, available to connect.
    Disconnected,
    /// Reaching the receiver, which over Wi-Fi Direct forms the group.
    Connecting,
    /// Making sure of the firewall zone (Miracast on the native build only).
    EnsuringFirewall,
    /// Waiting for the receiver's transport socket.
    WaitSocket,
    /// Connected; waiting for the media flow to start.
    WaitStreaming,
    /// Streaming.
    Streaming,
    /// Terminal error; the message describes the cause for the UI.
    Error,
}

impl SinkState {
    /// A session is under way (the UI shows progress).
    pub fn is_busy(self) -> bool {
        matches!(
            self,
            SinkState::Connecting
                | SinkState::EnsuringFirewall
                | SinkState::WaitSocket
                | SinkState::WaitStreaming
        )
    }
}

/// A sink's shared state. Every write leaves the contents consistent, so a lock
/// poisoned by a panic elsewhere is recovered.
#[derive(Debug, Default)]
pub struct SinkStatus {
    inner: Mutex<StatusInner>,
}

/// What the session settled on, which may be less than what the preferences
/// asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamLink {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Where the receiver is reached, and on which control port. A Miracast
    /// receiver is announced by MAC and has an IP only once the Wi-Fi Direct
    /// group exists.
    pub endpoint: Option<SocketAddr>,
    /// How many receivers are pulling the stream. `None` on the protocols that
    /// serve the one receiver picked.
    pub receivers: Option<u32>,
    /// There is sound to send and the receiver takes the picture alone.
    pub without_sound: bool,
}

#[derive(Clone, Debug)]
struct StatusInner {
    state: SinkState,
    message: Option<String>,
    link: Option<StreamLink>,
}

impl Default for StatusInner {
    fn default() -> Self {
        Self {
            state: SinkState::Disconnected,
            message: None,
            link: None,
        }
    }
}

impl SinkStatus {
    pub fn new() -> Self {
        Self::default()
    }

    /// The current state.
    pub fn state(&self) -> SinkState {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .state
    }

    /// The message attached to the current state (usually the error's cause).
    pub fn message(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .message
            .clone()
    }

    /// What the running session settled on, if it has got that far.
    pub fn link(&self) -> Option<StreamLink> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .link
    }

    /// Records what the session negotiated. Called once, before the first
    /// frame.
    pub fn set_link(&self, link: StreamLink) {
        tracing::info!(?link, "session negotiated");
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .link = Some(link);
    }

    /// Updates how many receivers are connected, once the session is running.
    ///
    /// Quiet unless the number changes: NDI polls it every second.
    pub fn set_receivers(&self, receivers: u32) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(link) = guard.link.as_mut()
            && link.receivers != Some(receivers)
        {
            tracing::info!(receivers, "receiver count changed");
            link.receivers = Some(receivers);
        }
    }

    /// Changes the state, keeping an error over `Disconnected` so the person
    /// can read its cause; [`Self::reset`] clears it.
    pub fn set(&self, state: SinkState) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.state == SinkState::Error && state == SinkState::Disconnected {
            return;
        }
        guard.state = state;
        if state != SinkState::Error {
            guard.message = None;
        }
        // The negotiated mode describes a running session; kept past the end,
        // "1920 × 1080 · 60 FPS" would stay on screen beside an idle receiver.
        if matches!(state, SinkState::Disconnected | SinkState::Error) {
            guard.link = None;
        }
    }

    /// Records a terminal error along with its cause.
    pub fn fail(&self, message: impl Into<String>) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.state = SinkState::Error;
        // A device's own words may be in it, and one NUL would make D-Bus
        // clients refuse the whole status.
        let mut message = message.into();
        message.retain(|c| c == '\n' || !c.is_control());
        guard.message = Some(message);
        guard.link = None;
    }

    /// Returns to idle, clearing any previous error (a fresh attempt).
    pub fn reset(&self) {
        *self.inner.lock().unwrap_or_else(PoisonError::into_inner) = StatusInner::default();
    }

    /// Returns to idle from an error; any other state stays.
    pub fn clear_error(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.state == SinkState::Error {
            *guard = StatusInner::default();
        }
    }
}

/// The one session a sink runs at a time. [`Self::run`] reports its end on the
/// status, and [`Self::stop`] asks for it.
#[derive(Default)]
pub struct SessionSlot {
    cancel: Mutex<Option<watch::Sender<bool>>>,
}

impl SessionSlot {
    /// Runs `session` until it ends or [`Self::stop`] flips the receiver it is
    /// handed, then sets `status` to disconnected or to the error. The slot
    /// stays taken until `session` returns or this future is dropped, so a
    /// stopped session still tearing down holds it.
    ///
    /// # Errors
    ///
    /// [`NdError::Protocol`] when the slot is taken, which leaves the status to
    /// the session that holds it; otherwise whatever `session` returns.
    pub async fn run<F, Fut>(&self, status: &SinkStatus, session: F) -> Result<()>
    where
        F: FnOnce(watch::Receiver<bool>) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let (cancel, cancelled) = watch::channel(false);
        {
            let mut slot = self.lock();
            if slot.is_some() {
                return Err(NdError::Protocol(
                    "a session with this receiver is still active or ending".into(),
                ));
            }
            *slot = Some(cancel);
        }
        let _taken = DropGuard::new(self, |slot| {
            slot.stop();
            slot.lock().take();
        });
        status.reset();
        let result = session(cancelled).await;
        match &result {
            Ok(()) => status.set(SinkState::Disconnected),
            Err(err) => status.fail(err.to_string()),
        }
        result
    }

    /// Asks the running session to end; nothing when none runs.
    pub fn stop(&self) {
        if let Some(cancel) = self.lock().as_ref() {
            cancel.send_replace(true);
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<watch::Sender<bool>>> {
        self.cancel.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A sink's stable identifying data (for the GUI list).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SinkInfo {
    /// Unique, stable identifier for the instance.
    pub id: String,
    /// Friendly name announced by the receiver (already sanitized).
    pub display_name: String,
    /// The protocol.
    pub kind: SinkKind,
    /// Address/host where applicable (Chromecast IP, P2P MAC, …).
    pub address: Option<String>,
}

/// How a receiver joins a session this computer hosts: the address it opens and
/// the code that lets it in, both per session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SinkAccess {
    /// Where to point the receiver, e.g. `http://192.168.1.20:8080`.
    pub url: String,
    /// The code the receiver types in to be let in.
    pub pin: String,
}

/// One service of a UPnP renderer, as plain strings, so that this crate
/// knows nothing of the protocol that uses it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpnpService {
    /// Where the service's actions are posted.
    pub control_url: String,
    /// The service type the renderer announced, version included. Actions
    /// are sent under this type, so its version is the one they use.
    pub service_type: String,
    /// Where the renderer describes the service's values, when it says.
    pub description_url: Option<String>,
}

/// Where a UPnP renderer is driven.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpnpRenderer {
    pub address: std::net::IpAddr,
    /// `AVTransport`: load, play, pause, seek, position.
    pub av_transport: UpnpService,
    /// `RenderingControl`: volume and mute, when the renderer has it.
    pub rendering_control: Option<UpnpService>,
    /// `ConnectionManager`: which formats the renderer accepts.
    pub connection_manager: Option<UpnpService>,
}

/// A connectable receiver. Implementations must be thread-safe.
#[async_trait]
pub trait Sink: Send + Sync {
    /// Stable identification for the UI.
    fn info(&self) -> SinkInfo;

    /// Discovered control endpoint, independent of an active stream.
    fn control_endpoint(&self) -> Option<SocketAddr> {
        None
    }

    /// A renderer that can be handed a file's URL and driven over UPnP: a
    /// DLNA television. `None` for every other kind of receiver.
    fn upnp_renderer(&self) -> Option<UpnpRenderer> {
        None
    }

    /// The state machine's current state.
    fn state(&self) -> SinkState;

    /// The message attached to [`SinkState::Error`], if any.
    fn error_message(&self) -> Option<String> {
        None
    }

    /// Leaves [`SinkState::Error`], whose cause the person has dealt with.
    /// Nothing by default, for a protocol whose errors only an attempt settles.
    fn clear_error(&self) {}

    /// What the running session negotiated, once it has.
    ///
    /// `None` for a receiver that is idle, still connecting, or of a protocol
    /// that does not report it.
    fn link(&self) -> Option<StreamLink> {
        None
    }

    /// How a receiver joins this session, for sinks that host it themselves.
    ///
    /// `None` for protocols that push to a receiver, and until the session is
    /// ready to be joined.
    fn access(&self) -> Option<SinkAccess> {
        None
    }

    /// The largest capture this protocol can carry, or `None` when it carries
    /// whatever it is given. Read before the capture opens, so it is the
    /// protocol's ceiling and not the mode a receiver negotiated.
    fn max_source_size(&self) -> Option<(u32, u32)> {
        None
    }

    /// Starts casting from an already open capture source.
    async fn start_stream(&self, source: CaptureSource) -> Result<()>;

    /// Ends the cast and returns the sink to [`SinkState::Disconnected`].
    async fn stop_stream(&self) -> Result<()>;
}

/// Sanitizes a name coming off the network (mDNS/P2P) before displaying it or
/// passing it as an argument to another process: any machine on the LAN
/// chooses what it announces.
pub fn sanitize_name(raw: &str) -> String {
    const MAX_CHARS: usize = 64;
    let cleaned: String = raw
        .chars()
        // Control characters (newlines included) and shell metacharacters; the
        // apostrophe of "Maria's TV" as its typographic form.
        .map(|c| if c == '\'' { '\u{2019}' } else { c })
        .filter(|c| !c.is_control() && !matches!(c, '"' | '\\' | '`' | '$' | ';'))
        .take(MAX_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "Unnamed receiver".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session that lasts until it is cancelled.
    async fn until_stopped(mut cancelled: watch::Receiver<bool>) -> Result<()> {
        cancelled.changed().await.map_err(|_| NdError::Cancelled)
    }

    #[tokio::test]
    async fn second_session_is_refused_and_the_first_still_stops() {
        let (slot, status) = (SessionSlot::default(), SinkStatus::new());
        let mut first = std::pin::pin!(slot.run(&status, |cancelled| {
            status.set(SinkState::Streaming);
            until_stopped(cancelled)
        }));
        assert!(futures::poll!(&mut first).is_pending());

        let refused = slot.run(&status, |_| async { Ok(()) }).await;
        assert!(matches!(refused, Err(NdError::Protocol(_))), "{refused:?}");
        assert_eq!(status.state(), SinkState::Streaming);

        slot.stop();
        let refused = slot.run(&status, |_| async { Ok(()) }).await;
        assert!(refused.is_err(), "the first is still ending");
        assert!(first.await.is_ok());
        assert_eq!(status.state(), SinkState::Disconnected);
        assert!(slot.run(&status, |_| async { Ok(()) }).await.is_ok());
    }

    #[tokio::test]
    async fn dropped_session_is_cancelled_and_frees_the_slot() {
        let (slot, status) = (SessionSlot::default(), SinkStatus::new());
        let worker = std::cell::Cell::new(None);
        {
            let mut session = std::pin::pin!(slot.run(&status, |cancelled| {
                worker.set(Some(cancelled.clone()));
                until_stopped(cancelled)
            }));
            assert!(futures::poll!(&mut session).is_pending());
        }
        assert!(*worker.take().unwrap().borrow());
        assert!(slot.run(&status, |_| async { Ok(()) }).await.is_ok());
    }

    #[tokio::test]
    async fn failed_session_leaves_its_reason() {
        let (slot, status) = (SessionSlot::default(), SinkStatus::new());
        let failed = slot
            .run(&status, |_| async {
                Err(NdError::Gst("no encoder".into()))
            })
            .await;
        assert!(failed.is_err());
        assert_eq!(status.state(), SinkState::Error);
        assert!(
            status
                .message()
                .is_some_and(|message| message.contains("no encoder"))
        );
        assert!(slot.run(&status, |_| async { Ok(()) }).await.is_ok());
        assert_eq!(status.message(), None);
    }

    #[test]
    fn files_offered_to_capable_protocols() {
        assert!(SinkKind::Chromecast.can_receive_files("192.168.1.2"));
        // A Chromecast announced without a usable address has nothing to send to.
        assert!(!SinkKind::Chromecast.can_receive_files(""));
        assert!(SinkKind::Dlna.can_receive_files("192.168.1.3"));
        assert!(SinkKind::WfdP2p.can_receive_files(""));
        assert!(!SinkKind::AirPlay.can_receive_files("192.168.1.2"));
        assert!(!SinkKind::Ndi.can_receive_files(""));
    }

    #[test]
    fn disconnect_keeps_error_state() {
        // A teardown that reports `Disconnected` must not hide why it failed.
        let status = SinkStatus::new();
        status.fail("no route\0\x1b to\nhost");
        status.set(SinkState::Disconnected);
        assert_eq!(status.state(), SinkState::Error);
        assert_eq!(status.message().as_deref(), Some("no route to\nhost"));
    }

    #[test]
    fn reset_clears_the_error() {
        let status = SinkStatus::new();
        status.fail("it failed");
        status.reset();
        assert_eq!(status.state(), SinkState::Disconnected);
        assert!(status.message().is_none());
    }

    #[test]
    fn progress_clears_stale_message() {
        let status = SinkStatus::new();
        status.fail("it failed");
        status.set(SinkState::Connecting);
        assert!(status.state().is_busy());
        assert!(status.message().is_none());
    }

    #[test]
    fn sanitize_strips_shell_metacharacters() {
        assert_eq!(sanitize_name("Living Room TV"), "Living Room TV");
        assert_eq!(sanitize_name("evil\"; rm -rf /"), "evil rm -rf /");
        assert_eq!(sanitize_name("line\nbreak"), "linebreak");
        assert_eq!(sanitize_name("Maria's TV"), "Maria\u{2019}s TV");
        assert_eq!(sanitize_name("   "), "Unnamed receiver");
        assert_eq!(sanitize_name(""), "Unnamed receiver");
        assert_eq!(sanitize_name(&"a".repeat(200)).chars().count(), 64);
    }

    #[test]
    fn airplay_is_only_listed() {
        for (kind, castable) in [
            (SinkKind::Ndi, true),
            (SinkKind::WebRtc, true),
            (SinkKind::Chromecast, true),
            (SinkKind::Dlna, true),
            (SinkKind::WfdP2p, true),
            (SinkKind::WfdMice, true),
            (SinkKind::AirPlay, false),
            (SinkKind::Dummy, false),
        ] {
            assert_eq!(kind.is_castable(), castable, "{kind:?}");
        }
    }
}
