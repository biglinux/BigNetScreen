//! Miracast over the local network (Microsoft's MS-MICE).
//!
//! The receiver announces itself over mDNS and listens for senders. Told where
//! the RTSP server of this computer is, it connects there, and the session is
//! the one Wi-Fi Direct carries ([`crate::rtsp`]). The PIN and the encryption
//! that the protocol leaves optional are not offered.

#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use nd_core::capture::CaptureSource;
use nd_core::sink::{
    SessionSlot, Sink, SinkInfo, SinkState, SinkStatus, StreamLink, sanitize_name,
};
use nd_core::stream_server::local_ip_towards;
use nd_core::{NdError, Result};
use nd_net::default_route::interface_towards;
use nd_net::firewall;

use crate::cast;
use crate::rtsp::{MAX_SOURCE_SIZE, RTSP_PORT};

/// The mDNS service a receiver listens for senders under.
pub const SERVICE_TYPE: &str = "_display._tcp.local.";

/// How long the receiver has to accept the control connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a called receiver has to connect back, after which it gives up too
/// (MS-MICE 3.1.2).
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

const PROTOCOL_VERSION: u8 = 1;
/// Commands.
const SOURCE_READY: u8 = 1;
const STOP_PROJECTION: u8 = 2;
/// Types of the values a message carries.
const FRIENDLY_NAME: u8 = 0;
const SOURCE_RTSP_PORT: u8 = 2;
const SOURCE_ID: u8 = 3;

/// A Miracast receiver on the local network.
pub struct MiceSink {
    info: SinkInfo,
    /// Where the receiver listens for senders.
    endpoint: SocketAddr,
    status: SinkStatus,
    session: SessionSlot,
}

impl MiceSink {
    /// `None` for a receiver announced over IPv6 alone: the session's URL and
    /// firewall zone are worked out for IPv4.
    pub fn announced(info: SinkInfo, endpoint: SocketAddr) -> Option<Arc<dyn Sink>> {
        endpoint.is_ipv4().then(|| {
            Arc::new(Self {
                info,
                endpoint,
                status: SinkStatus::new(),
                session: SessionSlot::default(),
            }) as Arc<dyn Sink>
        })
    }
}

#[async_trait]
impl Sink for MiceSink {
    fn info(&self) -> SinkInfo {
        self.info.clone()
    }

    fn state(&self) -> SinkState {
        self.status.state()
    }

    fn error_message(&self) -> Option<String> {
        self.status.message()
    }

    fn link(&self) -> Option<StreamLink> {
        self.status.link()
    }

    fn max_source_size(&self) -> Option<(u32, u32)> {
        Some(MAX_SOURCE_SIZE)
    }

    async fn start_stream(&self, source: CaptureSource) -> Result<()> {
        self.session
            .run(&self.status, |cancelled| {
                self.status.set(SinkState::Connecting);
                run(self.endpoint, source, &self.status, cancelled)
            })
            .await
    }

    async fn stop_stream(&self) -> Result<()> {
        self.session.stop();
        Ok(())
    }
}

/// Runs the whole session: firewall → control connection → RTSP → streaming.
async fn run(
    endpoint: SocketAddr,
    source: CaptureSource,
    status: &SinkStatus,
    cancelled: watch::Receiver<bool>,
) -> Result<()> {
    // Silence Wi-Fi Direct scanning for as long as this lasts (see `nd_core::radio`).
    let _radio = nd_core::radio::quiet();
    let our_ip = local_ip_towards(endpoint.ip())?;
    let listener = cast::listen(our_ip).await?;

    // Before the receiver is called: firewalld may ask for a password, and a
    // call waits [`ANSWER_TIMEOUT`] only.
    status.set(SinkState::EnsuringFirewall);
    let interface = interface_towards(endpoint.ip())
        .ok_or_else(|| NdError::Network(format!("no route leads to {endpoint}")))?;
    let lease = firewall::ensure_ports_open(&interface, cancelled.clone()).await?;
    let outcome = project(endpoint, listener, source, status, cancelled).await;
    firewall::release(lease).await;
    outcome
}

/// Calls the receiver to `listener` and streams to it until the session ends,
/// the receiver asks for the end or `cancelled` changes.
async fn project(
    endpoint: SocketAddr,
    listener: TcpListener,
    source: CaptureSource,
    status: &SinkStatus,
    mut cancelled: watch::Receiver<bool>,
) -> Result<()> {
    status.set(SinkState::Connecting);
    let connected = tokio::select! {
        biased;
        _ = cancelled.changed() => return Ok(()),
        connected = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(endpoint)) => connected,
    };
    let mut control = connected
        .map_err(|_| NdError::Network(format!("{endpoint} did not answer")))?
        .map_err(|err| NdError::Network(format!("could not connect to {endpoint}: {err}")))?;
    let sink_ip = endpoint.ip();
    let ours = listener.local_addr().map_err(NdError::network)?;
    let name = friendly_name(&nd_core::settings::current().display_name());
    let mut id = [0; 16];
    nd_core::secret::random_bytes(&mut id)?;

    let port = ours.port().to_be_bytes();
    let ready = message(
        SOURCE_READY,
        &[
            (FRIENDLY_NAME, &name),
            (SOURCE_RTSP_PORT, &port),
            (SOURCE_ID, &id),
        ],
    );
    status.set(SinkState::WaitSocket);
    control.write_all(&ready).await.map_err(NdError::network)?;

    let not_connected = |how: &str| {
        NdError::Protocol(format!(
            "the receiver {how}, or a firewall on this computer may be blocking TCP port \
             {RTSP_PORT}"
        ))
    };
    let (mut from_sink, mut to_sink) = control.split();
    let mut session = pin!(async {
        let mut asked_to_stop = pin!(stop_request(&mut from_sink));
        let answer =
            tokio::time::timeout(ANSWER_TIMEOUT, cast::accept(&listener, |ip| ip == sink_ip));
        let (connection, _) = tokio::select! {
            biased;
            answered = answer => answered.map_err(|_| {
                not_connected(
                    "was called and never connected back; it may be waiting for someone to \
                     accept there",
                )
            })??,
            asked = &mut asked_to_stop => {
                return asked.map_err(|_| {
                    not_connected("hung up without connecting back; it may have refused")
                });
            }
        };
        tokio::select! {
            outcome = cast::stream(connection, ours.ip(), sink_ip, false, source, status) => outcome,
            // One that only hangs up may still be playing: the RTSP connection tells.
            Ok(()) = &mut asked_to_stop => {
                tracing::info!("the receiver ended the Miracast session");
                Ok(())
            }
        }
    });
    let outcome = tokio::select! {
        outcome = &mut session => outcome,
        _ = cancelled.changed() => {
            tracing::info!("Miracast session ended at the user's request");
            Ok(())
        }
    };
    // `session` still holds the RTSP connection of a cancelled share: closed
    // before this message, it reads as a lost sender.
    let stop = message(STOP_PROJECTION, &[(FRIENDLY_NAME, &name), (SOURCE_ID, &id)]);
    if let Err(err) = to_sink.write_all(&stop).await {
        tracing::debug!(%err, "the receiver was gone before it was told of the end");
    }
    outcome
}

/// `name` as the protocol carries it: UTF-16, low byte first and without a
/// byte order mark, which receivers draw as a box. [`sanitize_name`] keeps it
/// far below the protocol's 520 bytes.
fn friendly_name(name: &str) -> Vec<u8> {
    sanitize_name(name)
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// A control message: its size, version and command, then each value after its
/// type and length. Numbers go high byte first.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the longest value is a name, far below 64 KiB"
)]
fn message(command: u8, values: &[(u8, &[u8])]) -> Vec<u8> {
    let mut message = vec![0, 0, PROTOCOL_VERSION, command];
    for (kind, value) in values {
        message.push(*kind);
        message.extend((value.len() as u16).to_be_bytes());
        message.extend(*value);
    }
    let length = message.len() as u16;
    if let Some(size) = message.first_chunk_mut() {
        *size = length.to_be_bytes();
    }
    message
}

/// Reads the receiver's messages until one asks for the end.
///
/// # Errors
///
/// When the receiver hangs up, or sends what is not a message.
async fn stop_request(control: &mut (impl AsyncRead + Unpin)) -> std::io::Result<()> {
    loop {
        let mut header = [0; 4];
        control.read_exact(&mut header).await?;
        let [high, low, _, command] = header;
        let size = u16::from_be_bytes([high, low])
            .checked_sub(4)
            .ok_or(std::io::ErrorKind::InvalidData)?;
        control.read_exact(&mut vec![0; size.into()]).await?;
        if command == STOP_PROJECTION {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The layout of MS-MICE 2.2.1, 2.2.2 and 2.2.7, written out by hand.
    #[test]
    fn messages_follow_the_specification() {
        let name = friendly_name("TV \u{e9}");
        let id = *b"0123456789abcdef";
        let ready = message(
            SOURCE_READY,
            &[
                (FRIENDLY_NAME, &name),
                (SOURCE_RTSP_PORT, &7236_u16.to_be_bytes()),
                (SOURCE_ID, &id),
            ],
        );
        let mut expected = vec![0, 39, 1, 1];
        expected.extend([0, 0, 8, b'T', 0, b'V', 0, b' ', 0, 0xe9, 0]);
        expected.extend([2, 0, 2, 0x1c, 0x44]);
        expected.extend([3, 0, 16]);
        expected.extend(id);
        assert_eq!(ready, expected);
        assert!(friendly_name(&"\u{1f4fa}".repeat(300)).len() <= 520);
    }

    #[tokio::test]
    async fn only_a_stop_message_asks_for_the_end() {
        let other = message(5, &[(6, &[2; 300])]);
        let stop = message(STOP_PROJECTION, &[(SOURCE_ID, &[7; 16])]);
        let ends = async |mut sent: &[u8]| stop_request(&mut sent).await.is_ok();
        assert!(ends(&stop).await);
        assert!(ends(&[other.clone(), stop.clone()].concat()).await);
        assert!(!ends(&other).await);
        for end in 0..stop.len() {
            assert!(!ends(&stop[..end]).await, "cut after {end} bytes");
        }
        assert!(!ends(&[0, 0, 1, 2]).await, "smaller than its own header");
    }

    /// Reads one control message and returns its command.
    async fn hear(control: &mut TcpStream) -> u8 {
        let size = control.read_u16().await.unwrap();
        let mut rest = vec![0; usize::from(size) - 2];
        control.read_exact(&mut rest).await.unwrap();
        rest[1]
    }

    /// Projects to `receiver`, which is given the control connection, where to
    /// open RTSP and what cancels the share.
    async fn project_to(
        receiver: impl AsyncFnOnce(TcpStream, SocketAddr, &watch::Sender<bool>),
    ) -> Result<()> {
        let sink = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = sink.local_addr().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rtsp = listener.local_addr().unwrap();
        let source = CaptureSource::media_file(
            nd_core::capture::MediaPlayback {
                control: None,
                start: None,
                source: nd_core::media::MediaSource::File("/nonexistent.mp4".into()),
                kind: nd_core::media::MediaKind::Video,
                title: String::new(),
                tracks: Default::default(),
            },
            (1920, 1080),
        );
        nd_core::test_support::use_plain_settings();
        let status = SinkStatus::new();
        let (cancel, cancelled) = watch::channel(false);
        let both = async {
            tokio::join!(
                project(endpoint, listener, source, &status, cancelled),
                async {
                    let (mut control, _) = sink.accept().await.unwrap();
                    assert_eq!(hear(&mut control).await, SOURCE_READY);
                    receiver(control, rtsp, &cancel).await;
                }
            )
        };
        let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), both)
            .await
            .expect("the session ends");
        outcome
    }

    #[tokio::test]
    async fn receiver_hears_the_end_whoever_asks_for_it() {
        for receiver_stops in [false, true] {
            project_to(async |mut control, rtsp, cancel| {
                let mut session = TcpStream::connect(rtsp).await.unwrap();
                let mut request = [0; 7];
                session.read_exact(&mut request).await.unwrap();
                assert_eq!(&request, b"OPTIONS");
                if receiver_stops {
                    let stop = message(STOP_PROJECTION, &[]);
                    control.write_all(&stop).await.unwrap();
                } else {
                    cancel.send_replace(true);
                }
                assert_eq!(hear(&mut control).await, STOP_PROJECTION);
                session.read_to_end(&mut Vec::new()).await.unwrap();
            })
            .await
            .unwrap();
        }
    }

    /// Whoever connects gets the screen, so it must be the receiver called.
    #[tokio::test]
    async fn another_host_is_not_the_receiver() {
        project_to(async |mut control, rtsp, cancel| {
            let stranger = tokio::net::TcpSocket::new_v4().unwrap();
            stranger.bind(([127, 0, 0, 2], 0).into()).unwrap();
            let mut stranger = stranger.connect(rtsp).await.unwrap();
            let mut sent = Vec::new();
            let closed = stranger.read_to_end(&mut sent).await;
            assert!(closed.is_err() || sent.is_empty(), "spoke to a stranger");

            let mut session = TcpStream::connect(rtsp).await.unwrap();
            let mut request = [0; 7];
            session.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"OPTIONS");
            cancel.send_replace(true);
            assert_eq!(hear(&mut control).await, STOP_PROJECTION);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn receiver_that_hangs_up_is_not_waited_for() {
        project_to(async |control, _, _| drop(control))
            .await
            .expect_err("the receiver refused the call");
    }
}
