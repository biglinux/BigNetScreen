//! Low-latency Cast mirroring (Cast Streaming, app 0F5096E8).
//!
//!   cargo run -p nd-chromecast --example cc_mirror -- <IP>            # pattern
//!   cargo run -p nd-chromecast --example cc_mirror -- <IP> screen 60  # screen
//!
//! Unlike `cc_cast` (Default Media Receiver + HTTP), there is no container and
//! no media player on the other end: the delay is the negotiated
//! `targetDelay`.

#[path = "terminal/logging.rs"]
mod logging;
#[path = "terminal/watched_session.rs"]
mod watched_session;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use nd_chromecast::cast::{self, CastReceiver};
use nd_chromecast::mirror_session;
use nd_core::pipeline::VideoSource;
use nd_core::sink::SinkStatus;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    logging::start("info,nd_chromecast=debug");

    let mut args = std::env::args().skip(1);
    let ip: IpAddr = args
        .next()
        .ok_or("usage: cc_mirror <IP> [screen] [seconds]")?
        .parse()?;
    let rest: Vec<String> = args.collect();
    let use_screen = rest.iter().any(|a| a == "screen");
    let secs: u64 = rest.iter().find_map(|a| a.parse().ok()).unwrap_or(60);

    let status = Arc::new(SinkStatus::new());
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    watched_session::stop_later(cancel, secs);
    let reporter = watched_session::print_states(status.clone());

    let capture = if use_screen {
        let monitor = nd_core::capture::SourceType::Monitor;
        let window = nd_capture::Requester::Window;
        let backend = nd_capture::select_backend_for(monitor, None, None, window).await;
        let source = backend.start(monitor).await?;
        eprintln!("capture: node {} {:?}", source.node_id, source.size);
        Some((backend, source))
    } else {
        None
    };
    let (video, size) = match &capture {
        Some((_, source)) => (source.video_source(), source.size_or((1920, 1080))),
        // An animated pattern with a clock: you can tell from across the room
        // whether the picture is live or frozen, and comparing the clock with
        // the local screen measures the delay with no instrumentation at all.
        // `WxH` on the command line drives the test pattern's size, which is
        // how a resolution can be exercised without a screen that has it.
        None => (
            VideoSource::Diagnostic,
            rest.iter()
                .find_map(|a| {
                    let (w, h) = a.split_once('x')?;
                    Some((w.parse().ok()?, h.parse().ok()?))
                })
                .unwrap_or((1280, 720)),
        ),
    };

    eprintln!("mirroring to {ip} for up to {secs}s…");
    let result = mirror_session::run(
        CastReceiver {
            address: SocketAddr::new(ip, cast::PORT),
            identity: &ip.to_string(),
        },
        video,
        None,
        size,
        &status,
        cancelled,
    )
    .await;
    reporter.abort();

    if let Some((backend, source)) = capture {
        let _ = backend.stop().await;
        drop(source);
    }

    watched_session::print_end(result, &status)
}
