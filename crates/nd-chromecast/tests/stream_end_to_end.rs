//! Integration test for the stream path, with no Chromecast required.
//!
//! A client socket handed to `multisocketsink` while the pipeline is in
//! `Null` is refused with only a `WARNING` on the bus, and the receiver gets
//! zero bytes; only the whole path shows that. Exercised here: HTTP server,
//! request triage, the descriptor handed to GStreamer, and real MPEG-TS bytes
//! on the connection.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use gst::prelude::*;
use gstreamer as gst;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use nd_core::pipeline::{self, StreamConfig, TS_HTTP_SINK_NAME, VideoSource};
use nd_core::stream_server::{CAST_MEDIA, StreamServer};

/// Standard transport-stream packets are 188 bytes with a sync byte.
const TS_PACKET_BYTES: usize = 188;

/// Are the required plugins present on this machine?
fn media_stack_available() -> bool {
    if pipeline::init().is_err() {
        return false;
    }
    let needed = ["mpegtsmux", "multisocketsink", "avenc_aac", "videotestsrc"];
    needed
        .iter()
        .all(|name| gst::ElementFactory::find(name).is_some())
        && !pipeline::probe_encoders().is_empty()
}

async fn read_http_response(stream: &mut TcpStream, want: usize) -> (String, Vec<u8>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];

    // Headers plus at least `want` bytes of body, with a deadline.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        let read = match tokio::time::timeout(Duration::from_secs(3), stream.read(&mut chunk)).await
        {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => n,
            Ok(Err(_)) => break,
            Err(_) => continue,
        };
        buffer.extend_from_slice(&chunk[..read]);

        if let Some(split) = buffer.windows(4).position(|w| w == b"\r\n\r\n")
            && buffer.len() >= split + 4 + want
        {
            break;
        }
    }

    let split = buffer
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .unwrap_or(buffer.len());
    let headers = String::from_utf8_lossy(&buffer[..split]).into_owned();
    let body = buffer[split..].to_vec();
    (headers, body)
}

/// A stream server with a test pattern behind it, on loopback.
struct TestStream {
    url: String,
    address: SocketAddr,
    pipeline: gst::Pipeline,
    cancel: tokio::sync::watch::Sender<bool>,
    serving: tokio::task::JoinHandle<nd_core::Result<()>>,
}

impl TestStream {
    async fn start() -> Self {
        assert!(
            media_stack_available(),
            "DEPENDENCY: GStreamer Cast media plugins are required"
        );
        nd_core::test_support::use_plain_settings();
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let server = StreamServer::bind(loopback, CAST_MEDIA)
            .await
            .expect("a stream server");
        let (url, address) = (server.url(), server.local_addr());
        let pipeline = test_pattern();
        let sink = pipeline.by_name(TS_HTTP_SINK_NAME).expect("the named sink");
        let (cancel, cancelled) = tokio::sync::watch::channel(false);
        let play = pipeline.clone();
        let serving = tokio::spawn(async move {
            let start = move || {
                play.set_state(gst::State::Playing)
                    .map(|_| ())
                    .map_err(|e| nd_core::NdError::Gst(e.to_string()))
            };
            server.serve(sink, start, cancelled).await
        });
        Self {
            url,
            address,
            pipeline,
            cancel,
            serving,
        }
    }

    /// Asks for `path` as the Chromecast would, up to `want` bytes of body.
    async fn get(&self, path: &str, want: usize) -> (String, Vec<u8>) {
        let mut client = TcpStream::connect(self.address).await.expect("connect");
        let request = format!("GET {path} HTTP/1.1\r\nHost: {}\r\n\r\n", self.address);
        client
            .write_all(request.as_bytes())
            .await
            .expect("send the GET");
        read_http_response(&mut client, want).await
    }

    async fn stop(self) {
        let _ = self.cancel.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), self.serving).await;
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// The pipeline of a small test pattern, as the session builds it.
fn test_pattern() -> gst::Pipeline {
    let encoder = pipeline::best_encoder(
        pipeline::GpuDriver::Unknown,
        pipeline::Acceleration::Allowed,
    )
    .expect("an encoder");
    let cfg = StreamConfig {
        width: 640,
        height: 480,
        encoder,
        ..Default::default()
    };
    let desc = pipeline::ts_http_pipeline_description(
        &cfg,
        &VideoSource::Test,
        nd_core::pipeline::VideoTarget::Exact((cfg.width, cfg.height)),
        None,
    );
    let (gst_pipeline, _events) =
        pipeline::build_pipeline(&desc, cfg.latency_ms()).expect("a pipeline");
    gst_pipeline
}

#[tokio::test(flavor = "multi_thread")]
async fn serves_mpegts_to_the_receiver() {
    let stream = TestStream::start().await;

    // `build_pipeline` has to leave `Null`, or `multisocketsink` refuses the
    // client and the stream is empty.
    let (_, state, _) = stream.pipeline.state(gst::ClockTime::from_seconds(1));
    assert_ne!(
        state,
        gst::State::Null,
        "the pipeline must not come back in Null: the sink would refuse the client"
    );

    let path = stream
        .url
        .rsplit_once('/')
        .map(|(_, token)| format!("/{token}"))
        .unwrap();
    let (headers, body) = stream.get(&path, 8192).await;

    assert!(headers.starts_with("HTTP/1.1 200 OK"), "{headers}");
    assert!(headers.contains("video/mp2t"), "{headers}");
    // A body terminated by EOF: with no declared length the stream can run
    // forever.
    assert!(!headers.contains("Content-Length"), "{headers}");

    assert!(
        body.len() >= 8192,
        "only {} bytes of media received (the Null-pipeline bug gave 0)",
        body.len()
    );
    for packet in body.as_chunks::<TS_PACKET_BYTES>().0 {
        assert_eq!(packet[0], 0x47, "MPEG-TS packet sync is broken");
        assert_eq!(packet[1] & 0x80, 0, "transport error flag is set");
    }
    stream.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_token_gets_nothing() {
    let stream = TestStream::start().await;
    let (headers, body) = stream.get("/wrong-token", 1).await;
    // 404 rather than 403: a portscan should not even confirm a server is here.
    assert!(headers.starts_with("HTTP/1.1 404"), "{headers}");
    assert!(body.is_empty(), "leaked {} bytes of media", body.len());
    stream.stop().await;
}
