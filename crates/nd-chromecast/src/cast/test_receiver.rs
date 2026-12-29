//! A local TLS peer that answers like a Cast receiver, for the tests of this
//! crate. It stands for the protocol, not for any physical receiver's
//! firmware.

use super::device_auth::*;
use super::wire::*;
use super::*;
use crate::mirror::NS_WEBRTC;
use prost::Message as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::sync::atomic::AtomicBool;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

/// Removes the test build's identity store for one receiver when the test
/// that connects to it ends.
pub(crate) struct IdentityStore(pub(crate) &'static str);

impl Drop for IdentityStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(crate::identity::test_store(self.0));
    }
}

pub(super) async fn receive<R: AsyncRead + Unpin>(reader: &mut R) -> CastMessage {
    tokio::time::timeout(Duration::from_secs(5), async {
        let length = reader.read_u32().await.unwrap() as usize;
        assert!(length <= MAX_MESSAGE_BYTES);
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).await.unwrap();
        CastMessage::decode(&bytes[..]).unwrap()
    })
    .await
    .expect("local TLS peer did not receive the expected control message")
}

pub(super) async fn send<W: AsyncWrite + Unpin>(writer: &mut W, message: CastMessage) {
    writer
        .write_all(&message.to_frame().unwrap())
        .await
        .unwrap();
    writer.flush().await.unwrap();
}

pub(super) async fn reply<W: AsyncWrite + Unpin>(
    writer: &mut W,
    source: &str,
    namespace: &str,
    value: Value,
) {
    let message = CastMessage::text(source, SOURCE_ID, namespace, &value.to_string());
    send(writer, message).await;
}

/// The answer to the LAUNCH `asked`: its app runs as `session_id`.
pub(super) fn launched(asked: &Value, session_id: &str, transport_id: &str) -> Value {
    json!({
        "type": "RECEIVER_STATUS", "requestId": asked["requestId"],
        "status": {"applications": [{
            "appId": asked["appId"], "sessionId": session_id, "transportId": transport_id,
        }]},
    })
}

/// The messages that arrive on `reader`, read by a task of its own: reading a
/// frame does not survive cancellation.
fn incoming_messages(
    mut reader: impl AsyncRead + Unpin + Send + 'static,
) -> mpsc::UnboundedReceiver<CastMessage> {
    let (messages, incoming) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(length) = reader.read_u32().await {
            let mut bytes = vec![0; length as usize];
            reader.read_exact(&mut bytes).await.unwrap();
            let _ = messages.send(CastMessage::decode(&bytes[..]).unwrap());
        }
    });
    incoming
}

/// Answers the identity challenge the way a receiver without DeviceAuth does.
pub(super) async fn decline_identity<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S) {
    let challenge = receive(stream).await;
    assert_eq!(challenge.namespace, NS_DEVICE_AUTH);
    let error = DeviceAuthMessage {
        challenge: None,
        response: None,
        error: Some(AuthError { error_type: 0 }),
    };
    let message = CastMessage::binary(
        PLATFORM_DEST,
        SOURCE_ID,
        NS_DEVICE_AUTH,
        error.encode_to_vec(),
    );
    send(stream, message).await;
}

/// The certificates the test receiver shows: its own, then its issuer's.
pub(super) fn test_chain() -> Vec<CertificateDer<'static>> {
    vec![
        CertificateDer::from_slice(include_bytes!("../../tests/fixtures/test-receiver.der")),
        CertificateDer::from_slice(include_bytes!("../../tests/fixtures/test-ca.der")),
    ]
}

pub(super) fn tls_acceptor() -> TlsAcceptor {
    let key = PrivateKeyDer::try_from(
        include_bytes!("../../tests/fixtures/test-receiver-key.der").to_vec(),
    )
    .unwrap();
    let config = rustls::ServerConfig::builder_with_provider(super::tls_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(test_chain(), key)
        .unwrap();
    TlsAcceptor::from(Arc::new(config))
}

/// Answers the identity challenge as a Cast device holding `key` does: its
/// certificate, and a signature over the nonce and this TLS certificate.
pub(super) async fn prove_identity<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    key: &[u8],
    device: &[u8],
) {
    let challenge = receive(stream).await;
    assert_eq!(challenge.namespace, NS_DEVICE_AUTH);
    let asked = DeviceAuthMessage::decode(&challenge.payload_binary.unwrap()[..])
        .unwrap()
        .challenge
        .unwrap();
    assert_eq!(asked.hash_algorithm, Some(SHA256));
    let nonce = asked.sender_nonce.unwrap();
    let key = ring::signature::RsaKeyPair::from_der(key).unwrap();
    let mut signature = vec![0; key.public().modulus_len()];
    let signed = [
        &nonce[..],
        include_bytes!("../../tests/fixtures/test-receiver.der"),
    ]
    .concat();
    key.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        &signed,
        &mut signature,
    )
    .unwrap();
    let answer = DeviceAuthMessage {
        challenge: None,
        response: Some(AuthResponse {
            signature,
            client_auth_certificate: device.to_vec(),
            intermediate_certificate: Vec::new(),
            signature_algorithm: Some(RSASSA_PKCS1V15),
            sender_nonce: Some(nonce),
            hash_algorithm: Some(SHA256),
            crl: None,
        }),
        error: None,
    };
    let message = CastMessage::binary(
        PLATFORM_DEST,
        SOURCE_ID,
        NS_DEVICE_AUTH,
        answer.encode_to_vec(),
    );
    send(stream, message).await;
}

/// A receiver that runs one app for each connection. The test answers its
/// media and mirroring requests, and [`Self::say`] speaks unasked.
pub(crate) struct TestReceiver {
    pub(crate) address: std::net::SocketAddr,
    heard: Arc<Mutex<Vec<Value>>>,
    said: mpsc::UnboundedSender<CastEvent>,
    /// The app runs on whatever STOP asks.
    pub(crate) keeps_app: Arc<AtomicBool>,
    server: tokio::task::JoinHandle<()>,
    identity: IdentityStore,
}

/// Takes one connection at a time and runs an app on it until the sender
/// leaves.
async fn serve_apps(
    listener: TcpListener,
    mut unasked: mpsc::UnboundedReceiver<CastEvent>,
    heard: Arc<Mutex<Vec<Value>>>,
    keeps_app: Arc<AtomicBool>,
    mut media: impl FnMut(&Value) -> Option<Value>,
) {
    loop {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = tls_acceptor().accept(socket).await.unwrap();
        decline_identity(&mut stream).await;
        serve_app(stream, &mut unasked, &heard, &keeps_app, &mut media).await;
    }
}

async fn serve_app(
    stream: impl AsyncRead + AsyncWrite + Send + 'static,
    unasked: &mut mpsc::UnboundedReceiver<CastEvent>,
    heard: &Mutex<Vec<Value>>,
    keeps_app: &AtomicBool,
    media: &mut impl FnMut(&Value) -> Option<Value>,
) {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut incoming = incoming_messages(reader);
    loop {
        let message = tokio::select! {
            Some(event) = unasked.recv() => {
                let CastEvent { source_id, namespace, payload } = event;
                reply(&mut writer, &source_id, &namespace, payload).await;
                continue;
            }
            message = incoming.recv() => message,
        };
        let Some(message) = message else { return };
        let asked: Value = serde_json::from_str(message.payload_utf8.as_deref().unwrap()).unwrap();
        let answer = match asked["type"].as_str().unwrap() {
            _ if [NS_MEDIA, NS_WEBRTC].contains(&message.namespace.as_str()) => {
                heard.lock().unwrap().push(asked.clone());
                media(&asked)
            }
            "LAUNCH" => Some(launched(&asked, "ours", TEST_APP)),
            "STOP" | "GET_STATUS" => {
                heard.lock().unwrap().push(asked.clone());
                let running = if keeps_app.load(Ordering::Relaxed) {
                    json!([{"sessionId": "ours"}])
                } else {
                    json!([])
                };
                Some(json!({
                    "type": "RECEIVER_STATUS", "status": {"applications": running},
                }))
            }
            _ => None,
        };
        let Some(mut payload) = answer else { continue };
        payload["requestId"] = asked["requestId"].clone();
        reply(
            &mut writer,
            &message.destination_id,
            &message.namespace,
            payload,
        )
        .await;
    }
}

/// The transport id of the app a [`TestReceiver`] runs.
pub(crate) const TEST_APP: &str = "test-app";

impl TestReceiver {
    /// `identity` names the receiver, one per test. `media` answers a request
    /// to the app, or leaves it unanswered with `None`.
    pub(crate) async fn start(
        identity: &'static str,
        media: impl FnMut(&Value) -> Option<Value> + Send + 'static,
    ) -> Self {
        nd_core::test_support::use_plain_settings();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let heard = Arc::new(Mutex::new(Vec::new()));
        let (said, unasked) = mpsc::unbounded_channel();
        let keeps_app = Arc::new(AtomicBool::new(false));
        let server = tokio::spawn(serve_apps(
            listener,
            unasked,
            heard.clone(),
            keeps_app.clone(),
            media,
        ));
        Self {
            address,
            heard,
            said,
            keeps_app,
            server,
            identity: IdentityStore(identity),
        }
    }

    /// Connects to it and starts `app_id`.
    pub(crate) async fn open(&self, app_id: &str) -> ConnectedApp {
        let channel = CastChannel::connect_to(self.announced()).await.unwrap();
        let app = channel.launch(app_id).await.unwrap();
        ConnectedApp { channel, app }
    }

    pub(crate) fn announced(&self) -> CastReceiver<'static> {
        CastReceiver {
            address: self.address,
            identity: self.identity.0,
        }
    }

    /// Sends a message of the app nobody asked for.
    pub(crate) fn say(&self, namespace: &str, payload: Value) {
        self.say_as(CastEvent {
            source_id: TEST_APP.into(),
            namespace: namespace.into(),
            payload,
        });
    }

    /// Sends a message nobody asked for, whoever it says it is from.
    pub(crate) fn say_as(&self, event: CastEvent) {
        self.said.send(event).unwrap();
    }

    /// The app closes the sender's connection, as when another sender takes
    /// the receiver.
    pub(crate) fn close_app(&self) {
        self.say(NS_CONNECTION, json!({"type": "CLOSE"}));
    }

    /// The requests to the app received so far, and its STOP.
    pub(crate) fn heard(&self) -> Vec<Value> {
        self.heard.lock().unwrap().clone()
    }

    /// Waits until the receiver was asked `kind` `times` times.
    pub(crate) async fn asked(&self, kind: &str, times: usize) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while self.heard().iter().filter(|m| m["type"] == kind).count() < times {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {times} {kind} in {:?}", self.heard()));
    }
}

impl Drop for TestReceiver {
    fn drop(&mut self) {
        self.server.abort();
    }
}
