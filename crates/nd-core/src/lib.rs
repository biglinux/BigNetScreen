//! # nd-core
//!
//! The GUI-free core of BigNetScreen, shared by every protocol crate, the
//! session service and the window:
//!
//! - the traits that isolate protocols and environments:
//!   [`provider::Provider`] discovers receivers, [`sink::Sink`] runs a session
//!   to one, and [`capture::CaptureBackend`] opens the screen through the
//!   portal or Mutter, so native and Flatpak builds share the same code;
//! - GStreamer pipeline construction ([`pipeline`]), where the encoding and
//!   latency policy for every transmission path lives;
//! - the preferences ([`settings`], [`latency`]) and the HTTP server Cast and
//!   DLNA receivers fetch the stream from ([`stream_server`]);
//! - the environment variables that diagnose a run ([`overrides`]);
//! - the burst ceiling Cast mirroring and Miracast send UDP by ([`pacing`]);
//! - what the tests of every crate share (`test_support`, behind the
//!   `test-support` feature);
//! - text escaped for the XML and HTML documents sent to receivers ([`xml`]).

pub mod capture;
pub mod dummy;
pub mod error;
pub mod latency;
mod matroska;
pub mod media;
pub mod meta;
pub mod overrides;
pub mod pacing;
pub mod persistence;
pub mod pipeline;
pub mod provider;
pub mod radio;
pub mod remux;
pub mod secret;
pub mod settings;
pub mod sink;
pub mod stream_server;
pub mod subtitles;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod virtual_sink;
pub mod xml;

pub use error::{NdError, Result};

/// Whether the program runs inside a Flatpak sandbox, where NetworkManager and
/// firewalld are out of reach.
pub fn is_sandboxed() -> bool {
    std::path::Path::new("/.flatpak-info").exists() || std::env::var_os("FLATPAK_ID").is_some()
}
