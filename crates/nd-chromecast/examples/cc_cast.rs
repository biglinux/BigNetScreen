//! A full cast to a real Chromecast over the HTTP path.
//!
//! ```sh
//! # test pattern (opens no capture dialog)
//! cargo run -p nd-chromecast --example cc_cast -- <receiver-ip>
//!
//! # the actual screen (the portal asks for permission the first time)
//! cargo run -p nd-chromecast --example cc_cast -- <receiver-ip> screen
//!
//! # duration in seconds (default 60)
//! cargo run -p nd-chromecast --example cc_cast -- <receiver-ip> screen 30
//! ```
//!
//! This takes over the receiver: the app on the TV or projector is started
//! and shows whatever is streamed. At the end (deadline or Ctrl-C) the session
//! is closed and the app is shut down.
//!
//! Find the IP with `cargo run -p nd-chromecast --example mdns_scan`.

#[path = "terminal/logging.rs"]
mod logging;
#[path = "terminal/watched_session.rs"]
mod watched_session;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use nd_chromecast::cast::{self, CastReceiver};
use nd_chromecast::session;
use nd_core::pipeline::VideoSource;
use nd_core::sink::SinkStatus;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    logging::start("info,nd_chromecast=debug");

    let mut args = std::env::args().skip(1);
    let Some(ip) = args.next() else {
        eprintln!("usage: cc_cast <Chromecast IP> [screen] [seconds]");
        eprintln!("     (find the IP with the mdns_scan example)");
        return Ok(());
    };
    let ip: IpAddr = ip.parse()?;

    let rest: Vec<String> = args.collect();
    let use_screen = rest.iter().any(|a| a == "screen");
    let secs: u64 = rest.iter().find_map(|a| a.parse().ok()).unwrap_or(60);

    let receiver = CastReceiver {
        address: SocketAddr::new(ip, cast::PORT),
        identity: &ip.to_string(),
    };
    let status = Arc::new(SinkStatus::new());
    let (cancel, cancelled) = tokio::sync::watch::channel(false);

    watched_session::stop_later(cancel, secs);
    let reporter = watched_session::print_states(status.clone());

    eprintln!("streaming to {ip} for up to {secs}s…");

    let result = if use_screen {
        let monitor = nd_core::capture::SourceType::Monitor;
        let window = nd_capture::Requester::Window;
        let backend = nd_capture::select_backend_for(monitor, None, None, window).await;
        let source = backend.start(monitor).await?;
        eprintln!(
            "capture started (node {}, {:?})",
            source.node_id, source.size
        );
        let outcome = session::run(receiver, source, &status, cancelled).await;
        let _ = backend.stop().await;
        outcome
    } else {
        eprintln!("streaming a 1280x720 test pattern");
        session::run_with_video(
            receiver,
            VideoSource::Test,
            None,
            (1280, 720),
            &status,
            cancelled,
        )
        .await
    };

    reporter.abort();

    watched_session::print_end(result, &status)
}
