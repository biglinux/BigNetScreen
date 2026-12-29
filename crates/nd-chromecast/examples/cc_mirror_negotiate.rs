//! Negotiates a Cast mirroring session and prints the result.
//!
//! cargo run -p nd-chromecast --example cc_mirror_negotiate -- <IP>
//!
//! It streams nothing yet: it checks that the device accepts the offer and
//! reports which UDP port it expects RTP on. This is the step that confirms
//! the low-latency path before investing in packetisation.

#[path = "terminal/logging.rs"]
mod logging;

use std::net::IpAddr;

use nd_chromecast::cast::{CastChannel, ConnectedApp};
use nd_chromecast::mirror::{self, MIRRORING_APP_ID, MirrorConfig, Negotiated};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    logging::start("info,nd_chromecast=debug");

    let ip: IpAddr = std::env::args()
        .nth(1)
        .ok_or("usage: cc_mirror_negotiate <receiver IP>")?
        .parse()?;

    let with_audio = std::env::args().nth(2).as_deref() != Some("video-only");

    println!("connecting to {ip}…");
    let channel = CastChannel::connect(ip, &ip.to_string()).await?;

    println!("starting the mirroring app {MIRRORING_APP_ID}…");
    let app = channel.launch(MIRRORING_APP_ID).await?;
    println!("app: transport={}", app.transport_id);
    let connected = ConnectedApp { channel, app };

    let cfg = MirrorConfig {
        with_audio,
        ..Default::default()
    };
    println!(
        "offering h264 {}x{}@{}{}…",
        cfg.width,
        cfg.height,
        cfg.fps,
        if with_audio {
            " + opus"
        } else {
            " (video only)"
        }
    );

    match mirror::negotiate(&connected, &cfg, 1).await {
        Ok(session) => print_session(&session),
        Err(err) => {
            println!("\n❌ failed: {err}");
            return Err(err.into());
        }
    }

    let _ = connected.channel.stop_app(&connected.app).await;
    Ok(())
}

fn print_session(session: &Negotiated) {
    println!("\n✅ mirroring negotiated");
    println!("   receiver UDP port: {}", session.answer.udp_port);
    println!("   accepted streams:  {:?}", session.answer.send_indexes);
    println!("   receiver SSRCs:    {:?}", session.answer.ssrcs);
    if let Some(v) = session.video() {
        println!("   video: ssrc={} pt={}", v.ssrc, v.payload_type);
    }
    if let Some(a) = session.audio() {
        println!("   audio: ssrc={} pt={}", a.ssrc, a.payload_type);
    }
}
