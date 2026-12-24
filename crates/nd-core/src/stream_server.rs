//! The HTTP server that delivers the stream to a receiver that fetches it.
//!
//! Cast (`LOAD`) and DLNA (`SetAVTransportURI`) both hand the receiver a URL,
//! and the receiver opens a `GET` back to us; this module is that other side,
//! shared by both. They differ only in how the response describes the body,
//! which is [`MediaType`].
//!
//! HTTP is hand-written because the pipeline's `multisocketsink` writes
//! straight into the receiver's socket, which means handing GStreamer the
//! descriptor once the headers are out; an HTTP framework does not give the
//! raw connection back halfway through a response. The surface is one `GET`
//! and one response that ends when the connection closes.
//!
//! The stream is the person's screen, so it is guarded three ways: a random
//! 128-bit token in the path (a wrong path gets `404`, never revealing that a
//! protected one exists), an allowlist of the one receiver address the session
//! was opened with, and a listener bound only to the interface that reaches
//! that receiver.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ops::ControlFlow;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use gio::prelude::*;
use gst::prelude::*;
use gstreamer as gst;
use tokio::net::{TcpListener, TcpStream};

use crate::{NdError, Result};

mod http;
mod join_points;
#[cfg(test)]
mod tests;

use http::{Verdict, response_headers, triage};
pub use http::{after_accept_error, read_request, request_line, write_bounded};
use join_points::mark_join_points;
pub use join_points::ts_payload;

/// What the response says about the body it is about to stream.
///
/// The body itself is the same H.264 + AAC transport stream in both cases; the
/// receivers just need to be told about it in their own vocabulary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaType {
    pub content_type: &'static str,
    /// Protocol-specific header lines, each already ending in CRLF. Empty for
    /// a receiver that needs nothing beyond the standard block.
    pub extra_headers: &'static str,
}

impl MediaType {
    /// The `DLNA.ORG_OP=…;DLNA.ORG_FLAGS=…` this response declares, for the
    /// item metadata to say the same: a renderer that sees the two disagree
    /// believes the metadata.
    pub fn dlna_features(&self) -> Option<&'static str> {
        let start = self.extra_headers.find("DLNA.ORG_OP=")?;
        let rest = &self.extra_headers[start..];
        Some(rest.split("\r\n").next().unwrap_or(rest))
    }
}

/// The Cast HTTP fallback: H.264 + AAC in MPEG-TS, nothing else to declare.
pub const CAST_MEDIA: MediaType = MediaType {
    content_type: "video/mp2t",
    extra_headers: "",
};

/// The same stream, described the way a DLNA renderer expects.
///
/// `transferMode.dlna.org: Streaming` is what the renderer asks for in its
/// `GET`; answering it is what separates a live stream from a file download.
/// The flags are the ones a Panasonic VIErA advertised for its own AVC_TS
/// profiles, and they decode to sender-paced (bit 31) plus s0-increasing and
/// sn-increasing (bits 27 and 26), DLNA's signature for content with no fixed
/// start and no end, plus streaming transfer mode and DLNA 1.5.
///
/// `DLNA.ORG_OP=00` says neither seek mode is available, which is the truth
/// for a live screen and stops a renderer from probing for byte ranges.
///
/// No `DLNA.ORG_PN`: the renderer's own `GetProtocolInfo` lists `video/mpeg:*`
/// and naming an exact profile only narrows what it will accept. Tested
/// against the explicit `AVC_TS_HD_60_AC3_T` profile with timestamped
/// 192-byte packets, which the same set also advertises: it played, and the
/// delay was identical. The simpler stream wins on a tie.
pub const DLNA_MEDIA: MediaType = MediaType {
    content_type: "video/mpeg",
    extra_headers: "transferMode.dlna.org: Streaming\r\n\
                    contentFeatures.dlna.org: DLNA.ORG_OP=00;\
                    DLNA.ORG_FLAGS=8d100000000000000000000000000000\r\n",
};

/// The same stream when it carries a file: [`DLNA_MEDIA`] plus the
/// connection-stalling flag (bit 21), which lets the renderer pause by no
/// longer reading. Measured on a Panasonic TX-75GX880: without it the set
/// lists only `Stop,Play` and answers `Pause` with 500; with it, it lists and
/// accepts `Pause` and keeps the connection through it. A screen keeps the
/// plain flags: paused from the remote, it would go on producing into a
/// connection nobody reads until the queue limit ended the session.
pub const DLNA_FILE_MEDIA: MediaType = MediaType {
    content_type: "video/mpeg",
    extra_headers: "transferMode.dlna.org: Streaming\r\n\
                    contentFeatures.dlna.org: DLNA.ORG_OP=00;\
                    DLNA.ORG_FLAGS=8d300000000000000000000000000000\r\n",
};

/// Finds the local IP of the interface that reaches `peer`.
///
/// A "connected" UDP socket sends nothing, but it makes the kernel pick the
/// route and with it the source address. The first interface is not enough:
/// on a machine with a VPN (Tailscale, say) the wrong IP leaves the Chromecast
/// unable to connect back.
///
/// # Errors
///
/// [`NdError::Network`] when no route leads to `peer`.
pub fn local_ip_towards(peer: IpAddr) -> Result<IpAddr> {
    let bind = if peer.is_ipv4() {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    };
    let socket = std::net::UdpSocket::bind(bind).map_err(NdError::network)?;
    socket.connect((peer, 9)).map_err(NdError::network)?;
    Ok(socket.local_addr().map_err(NdError::network)?.ip())
}

/// The stream server for one cast session.
pub struct StreamServer {
    listener: TcpListener,
    /// The secret path, leading slash included.
    path: String,
    /// The only IP allowed to fetch the stream.
    allowed: IpAddr,
    local_addr: SocketAddr,
    media: MediaType,
    attendance: Arc<Mutex<Attendance>>,
}

/// How long receivers stayed: the longest finished connection, each open one
/// by socket descriptor, and when the last one left.
#[derive(Default)]
struct Attendance {
    longest: Duration,
    open: HashMap<RawFd, Connection>,
    last_left: Option<Instant>,
}

struct Connection {
    since: Instant,
    /// The socket the sink writes to, by a descriptor of its own.
    stream: std::net::TcpStream,
}

impl Connection {
    /// Whether the socket takes more now, or never will.
    fn takes_more(&self) -> Result<bool> {
        let descriptor = self.stream.try_clone().map_err(NdError::network)?;
        let socket = gio::Socket::from_fd(descriptor.into()).map_err(NdError::network)?;
        let ready = SocketExt::condition_check(&socket, gio::glib::IOCondition::OUT);
        Ok(!ready.is_empty())
    }
}

/// The attendance, whatever a panicking holder left behind: it is only
/// timestamps.
fn lock(attendance: &Mutex<Attendance>) -> MutexGuard<'_, Attendance> {
    attendance
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

impl StreamServer {
    /// Brings the server up on the address that reaches `receiver`, at the
    /// port set in the preferences or, when that is `0`, one the kernel picks.
    ///
    /// # Errors
    ///
    /// [`NdError::Network`] when no route leads to `receiver`, the port cannot
    /// be bound or no token can be made.
    pub async fn bind(receiver: IpAddr, media: MediaType) -> Result<Self> {
        let local_ip = local_ip_towards(receiver)?;
        // Listening on this address alone keeps the stream off the other
        // interfaces (VPN, docker0, loopback).
        let listener = TcpListener::bind((local_ip, crate::settings::current().port))
            .await
            .map_err(NdError::network)?;
        let local_addr = listener.local_addr().map_err(NdError::network)?;
        let path = format!("/{}", crate::secret::random_token()?);

        tracing::info!(%local_addr, %receiver, "stream server listening");
        Ok(Self {
            listener,
            path,
            allowed: receiver,
            local_addr,
            media,
            attendance: Arc::default(),
        })
    }

    /// The longest any receiver has stayed connected, counting open ones.
    ///
    /// A television that probes and gives up never holds a connection for
    /// more than a couple of seconds; one that shows the picture does.
    pub fn longest_receiver(&self) -> Duration {
        let attendance = lock(&self.attendance);
        let now = Instant::now();
        attendance
            .open
            .values()
            .map(|connection| now - connection.since)
            .fold(attendance.longest, Duration::max)
    }

    /// How long the stream has gone without a receiver since the last one
    /// left; `None` while one is connected or before any came.
    pub fn abandoned_for(&self) -> Option<Duration> {
        let attendance = lock(&self.attendance);
        if attendance.open.is_empty() {
            attendance.last_left.map(|left| left.elapsed())
        } else {
            None
        }
    }

    /// Ends each receiver's connection once `sink` has written what it still
    /// queues: the end of a file, which the stream itself does not mark.
    pub async fn finish(&self, sink: &gst::Element) {
        let written = || sink.property::<u64>("bytes-served");
        let mut took_more = HashSet::new();
        loop {
            let before = written();
            tokio::time::sleep(FLUSH_PAUSE).await;
            if written() != before {
                took_more.clear();
                continue;
            }
            // The sink writes to a socket once it takes more, so one that does
            // for a whole pause while the count stands still has nothing
            // queued. One that does not belongs to a receiver that reads in
            // bursts.
            let mut flushed = true;
            for (id, connection) in &lock(&self.attendance).open {
                // Unknown, the still count decides: a stream left open keeps
                // the receiver waiting for more.
                let takes_more = connection.takes_more().unwrap_or_else(|err| {
                    tracing::warn!(%err, "could not check a receiver's stream");
                    true
                });
                if !takes_more {
                    took_more.remove(id);
                    flushed = false;
                } else if took_more.insert(*id) {
                    flushed = false;
                } else if let Err(err) = connection.stream.shutdown(std::net::Shutdown::Write) {
                    tracing::debug!(%err, "the receiver had already left");
                }
            }
            if flushed {
                return;
            }
        }
    }

    /// How the responses describe the stream.
    pub fn media(&self) -> MediaType {
        self.media
    }

    /// The URL to hand the receiver; it carries the secret path.
    pub fn url(&self) -> String {
        let host = match self.local_addr.ip() {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        };
        format!("http://{host}:{}{}", self.local_addr.port(), self.path)
    }

    /// The address the server listens on.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Serves connections until `cancel` fires.
    ///
    /// On every valid `GET` the socket is handed to the pipeline's
    /// `multisocketsink`: from then on the bytes go from GStreamer straight to
    /// the receiver, never passing through here.
    ///
    /// `on_first_client` is called when the first client is accepted: the
    /// hook for putting the pipeline into `Playing` (before that there is
    /// nowhere to write).
    ///
    /// # Errors
    ///
    /// [`NdError::Network`] when the receiver reads its only connection too
    /// slowly for the sink's queue limit, and whatever `on_first_client` returns.
    pub async fn serve<F>(
        &self,
        sink: gst::Element,
        mut on_first_client: F,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) -> Result<()>
    where
        F: FnMut() -> Result<()> + Send,
    {
        let mut slow_client = watch_clients(&sink, self.attendance.clone());
        drop_empty_buffers(&sink);
        if self.media != CAST_MEDIA {
            mark_join_points(&sink);
        }
        let mut served_any = false;
        let mut admitting = FuturesUnordered::new();

        loop {
            if *cancel.borrow() {
                return Ok(());
            }
            let admitted = tokio::select! {
                biased;
                _ = cancel.changed() => {
                    tracing::debug!("stream server stopped on request");
                    return Ok(());
                }
                Some(admitted) = admitting.next() => admitted,
                _ = slow_client.changed() => {
                    return Err(NdError::Network(
                        "the receiver stopped reading fast enough; the stream queue limit was reached".into(),
                    ));
                }
                accepted = self.listener.accept(), if admitting.len() < ADMITTED_AT_ONCE => {
                    match accepted {
                        // Another address must not take a place.
                        Ok((stream, peer)) if peer.ip() == self.allowed => {
                            admitting.push(self.admit(stream, peer));
                        }
                        Ok(_) => {}
                        Err(err) => http::after_accept_error(&err).await,
                    }
                    continue;
                }
            };

            let joined =
                admitted.is_some_and(|(stream, peer)| self.join_stream(stream, peer, &sink));
            if !joined {
                continue;
            }
            if !served_any {
                served_any = true;
                on_first_client()?;
            } else if self.media == CAST_MEDIA {
                // A receiver joining a running stream cannot decode until the
                // next key frame. A DLNA reader starts at the last one
                // instead (`mark_join_points`).
                request_key_frame(&sink);
            }
        }
    }

    /// Reads one request and answers it, unless it is a valid `GET`: then the
    /// stream's headers are written and the socket is returned for the sink.
    async fn admit(
        &self,
        mut stream: TcpStream,
        peer: SocketAddr,
    ) -> Option<(TcpStream, SocketAddr)> {
        let request = match read_request(&mut stream).await {
            Ok(request) => request,
            Err(err) => {
                tracing::debug!(%peer, %err, "request discarded");
                let _ = write_bounded(
                    &mut stream,
                    response_headers(Verdict::BadRequest, self.media).as_bytes(),
                )
                .await;
                return None;
            }
        };
        let verdict = triage(&request, &self.path, self.allowed, peer.ip());
        if verdict != Verdict::Stream {
            if verdict == Verdict::Forbidden {
                tracing::warn!(
                    %peer, expected = %self.allowed,
                    "refusing a stream request from another address"
                );
            } else {
                tracing::debug!(%peer, ?verdict, "request refused");
            }
            // Dropping the stream closes it; there is no shutdown wait.
            let _ = write_bounded(
                &mut stream,
                response_headers(verdict, self.media).as_bytes(),
            )
            .await;
            return None;
        }
        // Headers first; only then does GStreamer take the socket over.
        let headers = response_headers(Verdict::Stream, self.media);
        if let Err(err) = write_bounded(&mut stream, headers.as_bytes()).await {
            tracing::warn!(%peer, %err, "failed to write the headers");
            return None;
        }
        Some((stream, peer))
    }
}

/// Asks the encoder feeding `sink` for an IDR with its parameter sets.
fn request_key_frame(sink: &gst::Element) {
    let encoder = sink
        .parent()
        .and_then(|parent| parent.downcast::<gst::Bin>().ok())
        .and_then(|bin| bin.by_name(crate::pipeline::ENCODER_NAME));
    match encoder {
        Some(encoder) => {
            encoder.send_event(crate::pipeline::force_key_unit());
        }
        None => tracing::debug!("no encoder to ask for a key frame"),
    }
}

/// Keeps buffers without a byte, which a muxer may push, from
/// `multisocketsink`: it aborts the whole process on one.
fn drop_empty_buffers(sink: &gst::Element) {
    let Some(pad) = sink.static_pad("sink") else {
        return;
    };
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        |_, info| {
            let left = match &mut info.data {
                Some(gst::PadProbeData::Buffer(buffer)) => buffer.size(),
                Some(gst::PadProbeData::BufferList(list)) => {
                    if list.iter().any(|buffer| buffer.size() == 0) {
                        list.make_mut().foreach_mut(|buffer, _| {
                            ControlFlow::Continue((buffer.size() > 0).then_some(buffer))
                        });
                    }
                    list.len()
                }
                _ => return gst::PadProbeReturn::Ok,
            };
            if left == 0 {
                gst::PadProbeReturn::Drop
            } else {
                gst::PadProbeReturn::Ok
            }
        },
    );
}

/// Wires the sink's client signals: a removed client's socket is closed, and
/// the returned receiver changes when the last client is dropped for reading
/// too slowly.
fn watch_clients(
    sink: &gst::Element,
    attendance: Arc<Mutex<Attendance>>,
) -> tokio::sync::watch::Receiver<bool> {
    let (slow_client, slow_client_rx) = tokio::sync::watch::channel(false);
    sink.connect("client-removed", false, move |values| {
        // A panic would unwind into C, so even the element's own signature
        // is read without indexing.
        let status = values
            .get(2)
            .and_then(gst::glib::EnumValue::from_value)
            .map(|(_, status)| status.nick());
        // Still answerable here, before the client is gone: whether a receiver
        // that left got any of the stream tells a refused stream from a starved one.
        if let (Some(Ok(sink)), Some(Ok(socket))) = (
            values.first().map(|value| value.get::<gst::Element>()),
            values.get(1).map(|value| value.get::<gio::Socket>()),
        ) {
            let mut attendance = lock(&attendance);
            if let Some(connection) = attendance.open.remove(&socket.as_raw_fd()) {
                attendance.longest = attendance.longest.max(connection.since.elapsed());
            }
            attendance.last_left = Some(Instant::now());
            // A receiver may leave one connection unread and play another.
            if status == Some("slow") && attendance.open.is_empty() {
                slow_client.send_replace(true);
            }
            drop(attendance);
            let stats = sink.emit_by_name::<gst::Structure>("get-stats", &[&socket]);
            tracing::info!(
                bytes_sent = stats.get::<u64>("bytes-sent").ok(),
                connected_ms = stats
                    .get::<u64>("connect-duration")
                    .ok()
                    .map(|ns| ns / 1_000_000),
                status,
                "a receiver left the stream"
            );
        }
        None
    });
    // `multisocketsink` hands a removed client's socket back without
    // closing it. Closing it here rather than in each caller means no
    // protocol can leak a descriptor per disconnect.
    sink.connect("client-socket-removed", false, |values| {
        if let Some(Ok(socket)) = values.get(1).map(|value| value.get::<gio::Socket>()) {
            let _ = socket.close();
        }
        tracing::info!("the receiver disconnected from the stream");
        None
    });
    slow_client_rx
}

/// The kernel's share of a slow reader's backlog.
///
/// Left to autotuning, the send buffer grows toward `net.ipv4.tcp_wmem`'s
/// maximum (32 MiB on BigLinux), where a stopped reader's backlog piles up
/// out of `multisocketsink`'s sight and its queue limit fires tens of seconds
/// late. Fixed, the sink's own limit is the bound. 256 KiB, which the kernel
/// doubles, covers a 21 Mbit/s stream over a 150 ms round trip.
const SEND_BUFFER_BYTES: i32 = 256 * 1024;

/// How many connections are read at once: a television opens several while it
/// starts, and one it leaves idle must not hold the next back.
const ADMITTED_AT_ONCE: usize = 8;

/// How long the sink writes nothing before its queues count as empty.
const FLUSH_PAUSE: Duration = Duration::from_millis(500);

impl StreamServer {
    /// Whether the sink took the receiver's connection.
    fn join_stream(&self, stream: TcpStream, peer: SocketAddr, sink: &gst::Element) -> bool {
        match self.hand_socket_to_sink(stream, sink) {
            Ok(()) => tracing::info!(%peer, "receiver connected to the stream"),
            Err(err) => {
                tracing::error!(%peer, %err, "could not hand the socket to the pipeline");
                return false;
            }
        }
        true
    }

    /// Transfers ownership of the TCP socket to `multisocketsink`.
    ///
    /// tokio's descriptor is non-blocking, but `multisocketsink` writes from its
    /// own streaming thread and treats `EAGAIN` as a client error, so the socket
    /// is made blocking first. The `gio::Socket` takes ownership of the
    /// descriptor; if building it fails, the descriptor is closed there.
    fn hand_socket_to_sink(&self, stream: TcpStream, sink: &gst::Element) -> Result<()> {
        let std_stream = stream.into_std().map_err(NdError::network)?;
        let connection = Connection {
            since: Instant::now(),
            stream: std_stream.try_clone().map_err(NdError::network)?,
        };
        std_stream
            .set_nonblocking(false)
            .map_err(NdError::network)?;

        let socket = gio::Socket::from_fd(std::os::fd::OwnedFd::from(std_stream))
            .map_err(|e| NdError::Network(format!("gio::Socket: {e}")))?;
        // Linux's SOL_SOCKET and SO_SNDBUF. Without it the queue limit is not ours.
        const SOL_SOCKET: i32 = 1;
        const SO_SNDBUF: i32 = 7;
        if let Err(err) = socket.set_option(SOL_SOCKET, SO_SNDBUF, SEND_BUFFER_BYTES) {
            tracing::warn!(%err, "the stream socket keeps the kernel's send buffer");
        }

        // Before the sink has the socket: it may remove the client at once, which
        // must find the entry it ends.
        lock(&self.attendance)
            .open
            .insert(socket.as_raw_fd(), connection);
        sink.emit_by_name::<()>("add", &[&socket]);
        Ok(())
    }
}
