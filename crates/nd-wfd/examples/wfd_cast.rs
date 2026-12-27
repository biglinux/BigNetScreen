//! A full Miracast cast: forms the Wi-Fi Direct group, opens the port in
//! firewalld, negotiates WFD (M1–M7) and streams to the sink.
//!
//!   cargo run -p nd-wfd --example wfd_cast              # test pattern
//!   cargo run -p nd-wfd --example wfd_cast screen       # capture the screen
//!   cargo run -p nd-wfd --example wfd_cast virtual      # an extra desktop
//!
//! Requires the TV/projector to be in "Screen Mirroring" mode.
//! `WFD_PEER` selects an exact MAC address. `WFD_TEST_SECONDS` bounds the session.
//! `WFD_TEST_MEDIA` uses a synthetic video file, including its audio.

use std::net::IpAddr;
use std::time::Duration;

use nd_core::capture::{CaptureBackend, CaptureSource, SourceType};
use nd_core::pipeline::{AudioSource, VideoSource};
use nd_core::sink::SinkStatus;
use nd_net::firewall;
use nd_net::p2p::P2pDevice;
use nd_wfd::rtsp::{RTSP_PORT, WfdCastConfig, cast_to_sink};
use tokio::net::TcpListener;

/// Waits up to 40 s for a sink, the one `WFD_PEER` names if it is set.
async fn find_sink(device: &P2pDevice) -> nd_core::Result<Option<String>> {
    let target = std::env::var("WFD_PEER").ok();
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let sink = device.peers().await?.into_iter().find(|peer| {
            peer.is_wfd
                && target
                    .as_ref()
                    .is_none_or(|mac| peer.hw_address.eq_ignore_ascii_case(mac))
        });
        if let Some(sink) = sink {
            eprintln!("peer WFD: {} [{}]", sink.name, sink.hw_address);
            return Ok(Some(sink.path));
        }
    }
    Ok(None)
}

/// Casts `capture`, or a test pattern without one, as `WFD_TEST_MEDIA` and
/// `WFD_MAX_RES` change it.
fn cast_config(our_ip: IpAddr, sink_ip: IpAddr, capture: Option<&CaptureSource>) -> WfdCastConfig {
    let (mut video, source_size) = match capture {
        Some(source) => (source.video_source(), source.size_or((1920, 1080))),
        None => (VideoSource::Test, (1920, 1080)),
    };
    let audio = if let Ok(path) = std::env::var("WFD_TEST_MEDIA") {
        video = VideoSource::Media {
            source: nd_core::media::MediaSource::File(path.into()),
            kind: nd_core::media::MediaKind::Video,
            title: "BigNetScreen test".into(),
            subtitle: None,
        };
        AudioSource::MediaFile { track: Some(0) }
    } else {
        AudioSource::Silence
    };
    let mut cfg = WfdCastConfig::new(our_ip, sink_ip, video)
        .with_source_size(source_size)
        .with_audio(audio);
    // `WFD_MAX_RES=1280x720` caps the negotiated mode, for bisecting
    // interoperability problems with a specific sink.
    if let Ok(spec) = std::env::var("WFD_MAX_RES")
        && let Some((w, h)) = spec.split_once('x')
        && let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>())
    {
        eprintln!("capping the mode at {w}x{h} (WFD_MAX_RES)");
        cfg.max_resolution = (w, h);
        cfg.source_size = (w, h);
    }
    cfg
}

type Outcome = Result<(), Box<dyn std::error::Error>>;

/// Waits for the sink and casts to it until it leaves, capturing through a
/// `backend` the caller stops.
async fn cast(
    device: &P2pDevice,
    our_ip: IpAddr,
    source_type: Option<SourceType>,
    backend: &mut Option<Box<dyn CaptureBackend>>,
    status: &SinkStatus,
) -> Outcome {
    let listener = TcpListener::bind((our_ip, RTSP_PORT)).await?;
    eprintln!("RTSP/WFD on {our_ip}:{RTSP_PORT} — waiting for the sink (up to 40s)…");
    let (stream, addr) = tokio::time::timeout(Duration::from_secs(40), listener.accept()).await??;
    eprintln!("the sink connected from {addr}! negotiating + streaming…");

    // Real capture or a test pattern, depending on the argument.
    let capture = match source_type {
        Some(source_type) => {
            let selected = nd_capture::select_backend_for(
                source_type,
                Some(nd_wfd::rtsp::MAX_SOURCE_SIZE),
                None,
                nd_capture::Requester::Window,
            )
            .await;
            Some(backend.insert(selected).start(source_type).await?)
        }
        None => None,
    };
    let mut cfg = cast_config(our_ip, addr.ip(), capture.as_ref());
    cfg.shared_radio = device.radio_shared_with_station().await.unwrap_or(true);
    let result = cast_to_sink(stream, cfg, status).await;
    eprintln!("negotiated link: {:?}", status.link());
    Ok(result?)
}

/// Runs `session` for at most `WFD_TEST_SECONDS`. Reaching the end is a
/// success once something was streamed.
async fn until_deadline(session: impl Future<Output = Outcome>, status: &SinkStatus) -> Outcome {
    let seconds = std::env::var("WFD_TEST_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(180);
    if let Ok(result) = tokio::time::timeout(Duration::from_secs(seconds), session).await {
        return result;
    }
    eprintln!("test deadline reached; releasing session");
    if status.link().is_none() {
        return Err("test ended before streaming started".into());
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Outcome {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,nd_wfd=debug")),
        )
        .init();

    let mode = std::env::args().nth(1).unwrap_or_default();
    let source_type = match mode.as_str() {
        "screen" => Some(SourceType::Monitor),
        // An extra desktop rather than a copy of this one.
        "virtual" => Some(SourceType::Virtual),
        _ => None,
    };

    let device = P2pDevice::open().await?;
    device.start_find().await?;
    eprintln!("looking for a Miracast sink…");
    let found = find_sink(&device).await?;
    let Some(peer) = found else {
        let _ = device.stop_find().await;
        return Err("no matching Miracast sink found".into());
    };

    let connected = device
        .connect_and_wait(&peer, 4, Duration::from_secs(20))
        .await;
    let _ = device.stop_find().await;
    let (active, link) = connected?;
    let our_ip = IpAddr::V4(link.ip);
    eprintln!("group formed; our address: {our_ip}");

    // Without this, with firewalld active the sink cannot reach 7236.
    let interface = device
        .interface(&active)
        .await?
        .ok_or("the Wi-Fi Direct group has no network interface")?;
    let (_running, cancelled) = tokio::sync::watch::channel(false);
    let lease = match firewall::ensure_ports_open(&interface, cancelled).await {
        Ok(lease) => lease,
        Err(err) => {
            let _ = device.disconnect(&active).await;
            return Err(err.into());
        }
    };

    let mut backend = None;
    let status = SinkStatus::new();
    let session = cast(&device, our_ip, source_type, &mut backend, &status);
    let result = until_deadline(session, &status).await;

    if let Some(backend) = backend
        && let Err(err) = backend.stop().await
    {
        eprintln!("capture cleanup failed: {err}");
    }
    firewall::release(lease).await;
    let disconnected = device.disconnect(&active).await;

    result?;
    disconnected?;
    eprintln!("session ended.");
    Ok(())
}
