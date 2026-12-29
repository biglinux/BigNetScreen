//! The error type shared by the core and the protocol crates.

use thiserror::Error;

/// An error from any core layer.
#[derive(Debug, Error)]
pub enum NdError {
    /// Failure coming from GStreamer (init, pipeline parsing, state change).
    #[error("gstreamer: {0}")]
    Gst(String),

    /// No H.264 encoder of this computer works, whatever is played.
    #[error("encoder: {0}")]
    Encoder(String),

    /// Screen capture failure (portal/Mutter).
    #[error("capture: {0}")]
    Capture(String),

    /// Sound server failure (`pactl`, the virtual card).
    #[error("audio: {0}")]
    Audio(String),

    /// Protocol failure (WFD/RTSP negotiation, Cast channel).
    #[error("protocol: {0}")]
    Protocol(String),

    /// Network failure (D-Bus, NetworkManager, firewalld, sockets).
    #[error("network: {0}")]
    Network(String),

    /// Feature unavailable in the current environment (e.g. WFD under Flatpak).
    #[error("unsupported: {0}")]
    Unsupported(String),

    /// The receiver joined (or was paired with) and then never opened the
    /// connection back.
    ///
    /// A Miracast receiver that does this almost always accepts a new group, so
    /// the session tries again. The error carries the capture back, since
    /// opening another one would show the permission dialog again.
    // The field is `capture`, not `source`: `thiserror` reads a field called
    // `source` as the underlying error and demands it implement `Error`.
    #[error("protocol: {reason}")]
    SinkNeverConnected {
        capture: Box<crate::capture::CaptureSource>,
        reason: String,
    },

    /// Operation cancelled (e.g. the user disconnected mid-negotiation).
    #[error("cancelled")]
    Cancelled,
}

impl NdError {
    /// For `map_err` on a socket, D-Bus or HTTP failure.
    pub fn network(err: impl std::fmt::Display) -> Self {
        Self::Network(err.to_string())
    }

    /// For `map_err` on a malformed or refused protocol message.
    pub fn protocol(err: impl std::fmt::Display) -> Self {
        Self::Protocol(err.to_string())
    }
}

/// The crate's standard alias.
pub type Result<T> = std::result::Result<T, NdError>;
