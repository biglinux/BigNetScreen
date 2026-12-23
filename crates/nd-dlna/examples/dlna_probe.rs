//! Drives a renderer through one session by hand, printing each step.
//!
//! The session path has three places where a television can disagree with us
//! and only one of them shows up in the service's log as anything but a
//! timeout: discovery, the description, and each SOAP action. This runs them
//! in order and prints what came back.
//!
//! ```sh
//! cargo run -p nd-dlna --example dlna_probe
//! ```

use nd_core::sink::Sink;
use nd_dlna::{DlnaSink, avtransport, ssdp, upnp};

/// Runs one action and prints its answer and how long it took.
async fn report<T: std::fmt::Debug>(name: &str, action: impl Future<Output = nd_core::Result<T>>) {
    let at = std::time::Instant::now();
    match action.await {
        Ok(answer) => println!("{name}: {answer:?} in {:?}", at.elapsed()),
        Err(err) => println!("{name}: FAILED — {err}"),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("debug")),
        )
        .init();

    println!("searching for renderers…");
    let found = ssdp::search().await?;
    if found.is_empty() {
        println!("none answered");
        return Ok(());
    }
    for announcement in &found {
        println!("  {} at {}", announcement.usn, announcement.location);
    }

    let announcement = &found[0];
    let sink = DlnaSink::describe(announcement).await?;
    let location = upnp::Endpoint::parse(&announcement.location)
        .ok_or("the renderer announced a location that is not an http URL")?;
    let description = upnp::describe(&location).await?;
    let control = upnp::Service::find(&description, &location, avtransport::SERVICE)
        .ok_or("the renderer describes no AVTransport service")?;
    println!(
        "\n{} → {} ({})",
        sink.info().display_name,
        control.endpoint.url(),
        control.service_type()
    );

    // A URL that answers nothing: this probe is about whether the *control*
    // conversation works, and a renderer will still accept and report on one.
    let url = "http://127.0.0.1:1/probe.ts";

    report("Stop", avtransport::stop(&control)).await;
    let media = nd_core::stream_server::DLNA_MEDIA;
    report(
        "SetAVTransportURI",
        avtransport::set_uri(&control, url, "BigNetScreen", media),
    )
    .await;
    report("GetTransportInfo", avtransport::transport_state(&control)).await;
    let _ = avtransport::stop(&control).await;
    Ok(())
}
