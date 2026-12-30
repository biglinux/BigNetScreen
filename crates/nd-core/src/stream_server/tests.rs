//! The server against receivers on this computer.

use super::*;
use crate::pipeline::{self, PipelineGuard, StreamConfig, VideoSource, VideoTarget};
use join_points::{random_access, ts_pid};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const GET: &[u8] = b"GET /test HTTP/1.1\r\nHost: localhost\r\n\r\n";

/// A server at `/test` for a receiver on this computer.
async fn loopback_server(media: MediaType) -> StreamServer {
    StreamServer {
        listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
        path: "/test".into(),
        allowed: IpAddr::V4(Ipv4Addr::LOCALHOST),
        local_addr: "127.0.0.1:0".parse().unwrap(),
        media,
        attendance: Arc::default(),
    }
}

/// A receiver that asked for the stream.
async fn receiver(address: SocketAddr) -> TcpStream {
    let mut client = TcpStream::connect(address).await.expect("it connects");
    client.write_all(GET).await.expect("it asks");
    client
}

/// A pipeline ready to play into its `out` sink.
fn ready(description: &str) -> (PipelineGuard, gst::Element) {
    pipeline::init().expect("GStreamer starts");
    let built = gst::parse::launch(description)
        .expect("it parses")
        .downcast::<gst::Pipeline>()
        .expect("it is a pipeline");
    let guard = PipelineGuard::new(built);
    let sink = guard.pipeline().by_name("out").expect("its sink");
    play_state(guard.pipeline(), gst::State::Ready).expect("it gets ready");
    (guard, sink)
}

/// The test pattern as the server's receivers are sent it, and its sink.
fn test_pattern(mux_bitrate_bps: Option<u32>) -> (PipelineGuard, gst::Element) {
    let cfg = StreamConfig {
        width: 320,
        height: 240,
        ..Default::default()
    };
    let description = pipeline::ts_http_pipeline_description(
        &cfg,
        &VideoSource::Test,
        VideoTarget::Exact((320, 240)),
        mux_bitrate_bps,
    );
    let (built, _) = pipeline::build_pipeline(&description, cfg.latency_ms()).expect("it builds");
    let guard = PipelineGuard::new(built);
    let sink = guard
        .pipeline()
        .by_name(pipeline::TS_HTTP_SINK_NAME)
        .expect("its sink");
    (guard, sink)
}

fn play_state(pipeline: &gst::Pipeline, state: gst::State) -> Result<()> {
    pipeline
        .set_state(state)
        .map(|_| ())
        .map_err(NdError::network)
}

fn play(guard: &PipelineGuard) -> Result<()> {
    play_state(guard.pipeline(), gst::State::Playing)
}

#[test]
fn local_ip_is_routable() {
    // It does not depend on the real network: only on a route existing at all.
    let Ok(ip) = local_ip_towards(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))) else {
        return; // a machine with no external route (isolated CI)
    };
    assert!(!ip.is_unspecified(), "{ip}");
}

#[tokio::test]
async fn url_carries_host_port_and_token() {
    // The port would be the one this computer's settings name.
    let name = "stream_server::tests::url_carries_host_port_and_token";
    if crate::test_support::ran_alone(name, &[]) {
        return;
    }
    let server = StreamServer::bind(IpAddr::V4(Ipv4Addr::LOCALHOST), CAST_MEDIA)
        .await
        .unwrap();
    let url = server.url();
    assert!(url.starts_with("http://"), "{url}");
    assert_eq!(
        server.local_addr().ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "the stream is offered only on the receiver's side"
    );
    assert!(
        url.contains(&server.local_addr().port().to_string()),
        "{url}"
    );
    // 32 hex characters after the last slash.
    let token = url.rsplit('/').next().unwrap();
    assert_eq!(token.len(), 32, "{url}");
}

#[tokio::test]
async fn stranger_is_closed_unread() {
    pipeline::init().unwrap();
    let server = StreamServer {
        listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
        path: "/test".into(),
        allowed: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)),
        local_addr: "127.0.0.1:0".parse().unwrap(),
        media: CAST_MEDIA,
        attendance: Arc::default(),
    };
    let address = server.listener.local_addr().unwrap();
    let sink = gst::ElementFactory::make("multisocketsink")
        .build()
        .unwrap();
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(async move { server.serve(sink, || Ok(()), cancelled).await });
    // A stranger that says nothing would hold the receiver's place for the
    // whole request timeout.
    let mut stranger = TcpStream::connect(address).await.unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stranger.read_to_end(&mut answer))
        .await
        .expect("closed at once")
        .unwrap();
    assert!(answer.is_empty());
    cancel.send_replace(true);
    serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn idle_connection_holds_nobody_back() {
    pipeline::init().unwrap();
    let server = loopback_server(CAST_MEDIA).await;
    let address = server.listener.local_addr().unwrap();
    let sink = gst::ElementFactory::make("multisocketsink")
        .build()
        .unwrap();
    let (_cancel, cancelled) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(async move { server.serve(sink, || Ok(()), cancelled).await });
    let _idle = TcpStream::connect(address).await.unwrap();
    let mut second = TcpStream::connect(address).await.unwrap();
    second
        .write_all(b"GET /other HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut answer = String::new();
    tokio::time::timeout(Duration::from_secs(5), second.read_to_string(&mut answer))
        .await
        .expect("answered while the first says nothing")
        .unwrap();
    assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
    serving.abort();
}

/// A television asks for the headers before it plays.
#[tokio::test]
async fn probe_is_answered_and_let_go() {
    pipeline::init().unwrap();
    let server = loopback_server(CAST_MEDIA).await;
    let address = server.listener.local_addr().unwrap();
    let sink = gst::ElementFactory::make("multisocketsink")
        .build()
        .unwrap();
    let (_cancel, cancelled) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(async move { server.serve(sink, || Ok(()), cancelled).await });
    let mut probe = TcpStream::connect(address).await.unwrap();
    probe
        .write_all(b"HEAD /test HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut answer = String::new();
    tokio::time::timeout(Duration::from_secs(5), probe.read_to_string(&mut answer))
        .await
        .expect("closed once answered")
        .unwrap();
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
    assert!(answer.ends_with("\r\n\r\n"), "{answer}");
    serving.abort();
}

/// A receiver that asks for the stream and reads none of it, its receive
/// window small enough to stop the stream at once.
fn stalled_receiver(address: SocketAddr) -> gio::Socket {
    let client = gio::Socket::new(
        gio::SocketFamily::Ipv4,
        gio::SocketType::Stream,
        gio::SocketProtocol::Tcp,
    )
    .expect("a socket");
    // SOL_SOCKET/SO_RCVBUF on Linux; production socket options stay untouched.
    client.set_option(1, 8, 4096).expect("a small window");
    gio::prelude::SocketExt::connect(
        &client,
        &gio::InetSocketAddress::from_string("127.0.0.1", address.port().into())
            .expect("an address"),
        gio::Cancellable::NONE,
    )
    .expect("it connects");
    client.send(GET, gio::Cancellable::NONE).expect("it asks");
    client
}

#[tokio::test]
async fn stalled_reader_hits_queue_bound() {
    for (mux_bitrate_bps, media, bound) in [
        (Some(8_000_000), DLNA_MEDIA, 8_000_000),
        (None, CAST_MEDIA, 33_554_432),
    ] {
        let (guard, sink) = test_pattern(mux_bitrate_bps);
        // The stall runs against the 1 MiB floor instead, which the multiplex
        // fills in seconds.
        const FLOOR: u64 = 1_048_576;
        assert_eq!(sink.property::<i64>("units-max"), bound);
        sink.set_property("units-max", FLOOR as i64);
        let server = loopback_server(media).await;
        let client = stalled_receiver(server.listener.local_addr().unwrap());
        let (_cancel, cancelled) = tokio::sync::watch::channel(false);
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            server.serve(sink.clone(), || play(&guard), cancelled),
        )
        .await
        .expect("a stalled receiver must be disconnected");
        assert!(result.unwrap_err().to_string().contains("queue limit"));
        // The one reader's backlog: what reached the sink less what it sent.
        // The buffer that crosses the bound is queued whole, and a starved
        // multiplex sends its padding in large ones.
        let backlog = sink.property::<u64>("bytes-to-serve") - sink.property::<u64>("bytes-served");
        assert!(backlog < 2 * FLOOR, "{backlog} bytes queued");
        client.close().unwrap();
    }
}

/// `multisocketsink` leaves a removed client's socket open.
#[tokio::test]
async fn removed_receiver_socket_is_closed() {
    let (guard, sink) =
        ready("fakesrc is-live=true sizetype=fixed ! multisocketsink name=out sync=false");
    let _slow = watch_clients(&sink, Arc::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (served, _) = listener.accept().await.unwrap();
    let served = served.into_std().unwrap();
    let socket = gio::Socket::from_fd(std::os::fd::OwnedFd::from(served)).unwrap();
    play(&guard).unwrap();
    sink.emit_by_name::<()>("add", &[&socket]);
    sink.emit_by_name::<()>("remove", &[&socket]);
    let mut left = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut left))
        .await
        .expect("the receiver sees the end")
        .unwrap();
    assert!(socket.is_closed());
}

/// The receiver reads on and the sink, on a busy computer, has yet to write
/// what it queues.
#[tokio::test(start_paused = true)]
async fn late_sink_writes_before_the_end() {
    use std::io::{ErrorKind, Read, Write};

    const LEFT: &[u8] = b"the end of the film";
    pipeline::init().unwrap();
    let sink = gst::ElementFactory::make("multisocketsink")
        .build()
        .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut writer, _) = listener.accept().unwrap();
    writer.set_nonblocking(true).unwrap();
    let mut filled = 0;
    let full = loop {
        match writer.write(&[0; 65536]) {
            Ok(written) => filled += written,
            Err(err) => break err,
        }
    };
    assert_eq!(full.kind(), ErrorKind::WouldBlock);
    let server = loopback_server(CAST_MEDIA).await;
    let connection = Connection {
        since: Instant::now(),
        stream: writer.try_clone().unwrap(),
    };
    lock(&server.attendance)
        .open
        .insert(writer.as_raw_fd(), connection);
    let playing = async {
        tokio::time::sleep(FLUSH_PAUSE * 5 / 4).await;
        client.read_exact(&mut vec![0; filled]).unwrap();
        tokio::time::sleep(FLUSH_PAUSE).await;
        writer.write_all(LEFT).unwrap();
    };
    tokio::join!(server.finish(&sink), playing);
    let mut left = Vec::new();
    client.read_to_end(&mut left).unwrap();
    assert_eq!(left, LEFT);
}

/// `multisocketsink` aborts the process on a buffer without memory.
#[tokio::test]
async fn empty_buffers_are_dropped() {
    const SENT: &[u8] = b"a film";
    let (guard, sink) = ready("appsrc name=in ! multisocketsink name=out sync=false");
    let source = guard.pipeline().by_name("in").unwrap();
    let server = loopback_server(CAST_MEDIA).await;
    let address = server.listener.local_addr().unwrap();
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let begin = || {
        play(&guard)?;
        let (empty, film) = (gst::Buffer::new(), gst::Buffer::from_slice(SENT));
        let only_empty = gst::BufferList::from([empty.clone()]);
        let mixed = gst::BufferList::from([empty.clone(), film.clone()]);
        for (signal, pushed) in [
            ("push-buffer", empty.to_value()),
            ("push-buffer-list", only_empty.to_value()),
            ("push-buffer-list", mixed.to_value()),
            ("push-buffer", film.to_value()),
        ] {
            let flow = source.emit_by_name_with_values(signal, &[pushed]);
            assert_eq!(flow.unwrap().get(), Ok(gst::FlowReturn::Ok));
        }
        Ok(())
    };
    let watching = async {
        let mut client = receiver(address).await;
        let sent_twice = |seen: &[u8]| http_body(seen).len() >= 2 * SENT.len();
        let received = read_until(&mut client, sent_twice).await;
        cancel.send_replace(true);
        received
    };
    let serving = server.serve(sink, begin, cancelled);
    let (served, received) = tokio::join!(serving, watching);
    served.unwrap();
    assert_eq!(http_body(&received), SENT.repeat(2));
}

#[tokio::test]
async fn bursty_reader_gets_the_whole_end() {
    const SENT: usize = 4 * 1024 * 1024;
    let (guard, sink) = ready(
        "fakesrc num-buffers=64 sizetype=fixed sizemax=65536 filltype=zero ! \
         multisocketsink name=out sync=false",
    );
    let server = loopback_server(CAST_MEDIA).await;
    let address = server.listener.local_addr().unwrap();
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let serving = server.serve(sink.clone(), || play(&guard), cancelled);
    let watching = async {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(65536).unwrap();
        let mut client = socket.connect(address).await.unwrap();
        client.write_all(GET).await.unwrap();
        let mut received = Vec::new();
        loop {
            let before = received.len();
            let mut burst = (&mut client).take(1024 * 1024);
            burst.read_to_end(&mut received).await.unwrap();
            if received.len() == before {
                break;
            }
            // Longer than the sink's standstill that ends a stream.
            tokio::time::sleep(2 * FLUSH_PAUSE).await;
        }
        cancel.send_replace(true);
        http_body(&received).len()
    };
    let ending = async {
        while sink.property::<u64>("bytes-to-serve") < SENT as u64 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        server.finish(&sink).await;
    };
    let all = async { tokio::join!(serving, watching, ending) };
    let (served, received, ()) = tokio::time::timeout(Duration::from_secs(30), all)
        .await
        .expect("the stream ends");
    served.unwrap();
    assert_eq!(received, SENT);
}

/// A receiver that leaves a connection unread and plays another keeps the
/// session; one that reads none ends it.
#[tokio::test]
async fn last_unread_connection_ends_stream() {
    let (guard, sink) = ready(
        "fakesrc sizetype=fixed sizemax=65536 filltype=zero ! identity sleep-time=1000 ! \
         valve name=start drop=true ! \
         multisocketsink name=out sync=false unit-format=bytes units-max=4194304",
    );
    let server = loopback_server(CAST_MEDIA).await;
    let address = server.listener.local_addr().unwrap();
    let (_cancel, cancelled) = tokio::sync::watch::channel(false);
    let serving = server.serve(sink, || play(&guard), cancelled);
    let connections = || lock(&server.attendance).open.len();
    let watching = async {
        let mut clients = Vec::new();
        for _ in 0..2 {
            clients.push(receiver(address).await);
            while connections() < clients.len() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        // Sent sooner, the first could fill its queue alone.
        let start = guard.pipeline().by_name("start").unwrap();
        start.set_property("drop", false);
        let mut chunk = vec![0; 1024 * 1024];
        while connections() == 2 {
            assert!(clients[0].read(&mut chunk).await.unwrap() > 0);
        }
        for _ in 0..50 {
            assert!(clients[0].read(&mut chunk).await.unwrap() > 0);
        }
        assert_eq!(connections(), 1, "the one being read goes on");
        // Read no more, but open.
        std::future::pending::<()>().await;
        drop(clients);
    };
    let ended = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::select! {
            biased;
            () = watching => unreachable!("it waits for the end"),
            ended = serving => (ended, connections()),
        }
    });
    let (ended, open) = ended.await.expect("no connection is read");
    assert!(matches!(ended, Err(NdError::Network(_))), "{ended:?}");
    assert_eq!(open, 0);
}

/// The video elementary stream inside a transport stream: the payloads of
/// the PID whose PES carries stream id 0xE0, concatenated.
fn video_payload(ts: &[u8]) -> Vec<u8> {
    let mut pid = None;
    let mut out = Vec::new();
    for packet in ts.as_chunks::<188>().0.iter().filter(|p| p[0] == 0x47) {
        let this = ts_pid(packet);
        let Some(payload) = ts_payload(packet) else {
            continue;
        };
        if packet[1] & 0x40 != 0 && payload.starts_with(&[0, 0, 1, 0xe0]) {
            pid = Some(this);
        }
        if pid == Some(this) {
            out.extend_from_slice(payload);
        }
    }
    out
}

/// What follows the response headers, or nothing before they end.
fn http_body(response: &[u8]) -> &[u8] {
    response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(&[], |end| &response[end + 4..])
}

/// The PTS (90 kHz) of each video key frame: a PES of stream id 0xE0
/// whose first packet flags random access.
fn key_frame_pts(ts: &[u8]) -> Vec<u64> {
    let mut found = Vec::new();
    for packet in ts.as_chunks::<188>().0.iter().filter(|p| p[0] == 0x47) {
        let Some(pes) = ts_payload(packet) else {
            continue;
        };
        if packet[1] & 0x40 != 0
            && pes.starts_with(&[0, 0, 1, 0xe0])
            && random_access(packet)
            && pes.get(7).is_some_and(|flags| flags & 0x80 != 0)
            && let Some(&[a, b, c, d, e]) = pes.get(9..14)
        {
            found.push(
                (u64::from((a >> 1) & 0x07) << 30)
                    | (u64::from(b) << 22)
                    | (u64::from(c >> 1) << 15)
                    | (u64::from(d) << 7)
                    | u64::from(e >> 1),
            );
        }
    }
    found
}

/// What `client` is sent, until `enough` of it holds or ten seconds pass.
async fn read_until(client: &mut TcpStream, enough: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let mut received = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while !enough(&received) && client.read_buf(&mut received).await.is_ok_and(|n| n > 0) {}
    })
    .await;
    received
}

/// The type of the first coded slice of an H.264 stream: 5 opens a key frame.
fn first_slice(video: &[u8]) -> Option<u8> {
    video
        .windows(4)
        .find(|w| w[..3] == [0, 0, 1] && matches!(w[3] & 0x1f, 1 | 5))
        .map(|w| w[3] & 0x1f)
}

#[tokio::test]
async fn late_receiver_starts_at_key_frame() {
    // A key frame a second, as the DLNA stream has; at the higher rate the
    // muxer pads ahead of each key frame within the same write.
    for mux_bitrate_bps in [2_000_000, 15_000_000] {
        let (guard, sink) = test_pattern(Some(mux_bitrate_bps));
        let server = loopback_server(DLNA_MEDIA).await;
        let address = server.listener.local_addr().unwrap();
        let (cancel, cancelled) = tokio::sync::watch::channel(false);
        let serving = server.serve(sink, || play(&guard), cancelled);
        let watching = async {
            // The first receiver starts the pipeline and keeps it running until
            // its stream holds a second key frame to join at.
            let mut first = receiver(address).await;
            let received =
                read_until(&mut first, |sent| key_frame_pts(http_body(sent)).len() >= 2).await;
            let stream_key_frames = key_frame_pts(http_body(&received));
            assert!(stream_key_frames.len() >= 2, "{stream_key_frames:?}");

            let draining = async { tokio::io::copy(&mut first, &mut tokio::io::sink()).await };
            let joining = async {
                let mut second = receiver(address).await;
                read_until(&mut second, |sent| {
                    !key_frame_pts(http_body(sent)).is_empty()
                })
                .await
            };
            let received = tokio::select! {
                drained = draining => unreachable!("the first receiver was left: {drained:?}"),
                received = joining => received,
            };
            cancel.send_replace(true);
            (stream_key_frames, received)
        };
        let (served, (stream_key_frames, received)) = tokio::join!(serving, watching);
        served.unwrap();

        let body = http_body(&received);
        let joined_at = key_frame_pts(body).first().copied();
        assert!(
            joined_at > stream_key_frames.first().copied(),
            "{mux_bitrate_bps} bit/s: a late receiver joins at a key frame after the \
             stream's first: joined at {joined_at:?}, stream key frames at {stream_key_frames:?}"
        );
        // Its first packet is the PAT, and its first picture a key frame.
        assert_eq!(
            body.get(..3),
            Some(&[0x47, 0x40, 0x00][..]),
            "{mux_bitrate_bps} bit/s: joined mid-stream"
        );
        assert_eq!(
            first_slice(&video_payload(body)),
            Some(5),
            "{mux_bitrate_bps} bit/s: a receiver that joins late starts before a key frame"
        );
    }
}
