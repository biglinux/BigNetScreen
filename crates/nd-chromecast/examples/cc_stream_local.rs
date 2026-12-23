//! Validates the stream server without a Chromecast.
//!
//! It brings up the HTTP server and the pipeline (a test pattern) listening on
//! `127.0.0.1`, prints the URL and serves it. In another terminal:
//!
//! ```sh
//! curl -s -o /tmp/cc.ts --max-time 5 '<printed URL>'
//! ffprobe /tmp/cc.ts        # should show H.264 + AAC in MPEG-TS
//! ```
//!
//! This exercises the riskiest step of the path: handing `multisocketsink` a
//! socket descriptor whose headers have already been written.
//!
//!   cargo run -p nd-chromecast --example cc_stream_local

#[path = "terminal/logging.rs"]
mod logging;

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use gst::prelude::*;
use gstreamer as gst;

use nd_core::pipeline::{self, StreamConfig, TS_HTTP_SINK_NAME, VideoSource};
use nd_core::stream_server::{CAST_MEDIA, StreamServer};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    logging::start("info,nd_chromecast=debug");

    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(20);

    // The "receiver" is localhost itself.
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let server = StreamServer::bind(loopback, CAST_MEDIA).await?;

    let (gst_pipeline, _events) = test_pattern()?;
    let sink = gst_pipeline
        .by_name(TS_HTTP_SINK_NAME)
        .expect("the pipeline has its multisocketsink");

    println!("URL:     {}", server.url());
    println!(
        "\ntest:    curl -s -o /tmp/cc.ts --max-time 5 '{}'",
        server.url()
    );
    println!("         ffprobe /tmp/cc.ts\n");
    println!("serving for {secs}s…\n");

    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let play = gst_pipeline.clone();

    let serving = tokio::spawn(async move {
        server
            .serve(
                sink,
                move || {
                    println!(">>> client connected; the pipeline plays");
                    play.set_state(gst::State::Playing)
                        .map(|_| ())
                        .map_err(|e| nd_core::NdError::Gst(e.to_string()))
                },
                cancel_rx,
            )
            .await
    });

    tokio::time::sleep(Duration::from_secs(secs)).await;
    let _ = cancel_tx.send(true);
    let _ = serving.await;
    let _ = gst_pipeline.set_state(gst::State::Null);

    println!("done.");
    Ok(())
}

/// The pipeline of a 1280x720 test pattern, as a session builds it.
fn test_pattern() -> nd_core::Result<(gst::Pipeline, pipeline::PipelineEvents)> {
    let encoder = pipeline::best_encoder(
        pipeline::GpuDriver::Unknown,
        pipeline::Acceleration::Allowed,
    )?;
    let cfg = StreamConfig {
        width: 1280,
        height: 720,
        encoder,
        ..Default::default()
    };
    let desc = pipeline::ts_http_pipeline_description(
        &cfg,
        &VideoSource::Test,
        nd_core::pipeline::VideoTarget::Exact((cfg.width, cfg.height)),
        None,
    );
    println!("\nencoder: {encoder:?}");
    pipeline::build_pipeline(&desc, cfg.latency_ms())
}
