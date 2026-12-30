//! The front door: the page, the PIN check and the WHEP proxy. The WHEP element
//! listens on the loopback interface only, and receivers reach it through here
//! once their PIN is accepted:
//!
//! 1. `GET /`: the page, which holds no secret.
//! 2. `POST /pin`: the four digits. `200` with the session token, `403`, or
//!    `429` for a while after too many wrong ones.
//! 3. `POST /whep?token=…`, `PATCH`/`DELETE /whep/resource/<id>?token=…`:
//!    forwarded to the element; a wrong token is a `404`.
//!
//! No TLS: no authority certifies a private address, so a TV would reject the
//! page.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};

use nd_core::Result;
use nd_core::secret::same_secret;

/// Cap on any request body (an SDP offer is a few kilobytes).
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_CLIENTS: usize = 32;
/// Connections one address may hold at once. The page makes its requests one
/// after another, so a browser needs one or two; the rest stay for others.
const MAX_CLIENTS_PER_PEER: usize = 4;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(60);
/// Wrong PINs tolerated from one address before it is locked out.
const PIN_ATTEMPTS: u32 = 5;
/// Wrong PINs tolerated from all addresses together before the door locks for
/// everyone, since lockouts per address let many addresses guess in parallel. A
/// single address that waits out its own lockouts reaches it too.
const PIN_ATTEMPTS_ALL: u32 = 4 * PIN_ATTEMPTS;
/// Addresses whose attempts are remembered; past this, addresses that are
/// not locked out are forgotten, and the shared limit still applies.
const MAX_TRACKED_PEERS: usize = 256;
/// How long the door stays locked the first time; each later lockout in the
/// same publication lasts twice the one before, up to [`PIN_LOCKOUT_MAX`].
const PIN_LOCKOUT: Duration = Duration::from_secs(30);
const PIN_LOCKOUT_MAX: Duration = Duration::from_secs(15 * 60);
/// Time given to the element behind the door to answer.
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(15);
/// How long to retry while the element starts. `webrtcsink` opens its WHEP
/// server only after the first frames, and a receiver that arrives before that
/// has to wait.
const UPSTREAM_STARTUP: Duration = Duration::from_secs(8);
const UPSTREAM_RETRY: Duration = Duration::from_millis(200);

/// What a session hands to its front door.
#[derive(Clone, Debug)]
pub struct FrontDoorConfig {
    pub pin: String,
    pub token: String,
    /// Loopback port the WHEP element listens on.
    pub whep_port: u16,
    /// The rendered page.
    pub page: String,
}

#[derive(Debug, Default)]
struct PinGuard {
    failures: u32,
    locked_until: Option<Instant>,
    /// The length of the last lockout, kept through a right PIN so that
    /// someone else joining does not hand short lockouts back to a guesser.
    last_lockout: Option<Duration>,
}

impl PinGuard {
    fn locked(&self, now: Instant) -> bool {
        self.locked_until.is_some_and(|until| now < until)
    }

    /// Counts a wrong PIN; `true` when it locks this guard.
    fn fail(&mut self, limit: u32, now: Instant) -> bool {
        self.failures += 1;
        if self.failures < limit {
            return false;
        }
        let lockout = self
            .last_lockout
            .map_or(PIN_LOCKOUT, |last| (last * 2).min(PIN_LOCKOUT_MAX));
        self.failures = 0;
        self.last_lockout = Some(lockout);
        self.locked_until = Some(now + lockout);
        true
    }
}

/// Wrong-PIN accounting per address, plus one shared limit.
#[derive(Debug, Default)]
struct PinGuards {
    all: PinGuard,
    peers: HashMap<IpAddr, PinGuard>,
}

impl PinGuards {
    fn locked(&self, peer: IpAddr, now: Instant) -> bool {
        self.all.locked(now) || self.peers.get(&peer).is_some_and(|guard| guard.locked(now))
    }
}

struct Shared {
    config: FrontDoorConfig,
    guards: Mutex<PinGuards>,
    /// Open connections per address; never locked together with `guards`.
    connections: Mutex<HashMap<IpAddr, usize>>,
}

/// A connection counted against its address's share until it is dropped.
struct PeerConnection {
    shared: Arc<Shared>,
    ip: IpAddr,
}

impl PeerConnection {
    fn admit(shared: &Arc<Shared>, ip: IpAddr) -> Option<Self> {
        let mut connections = shared
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let open = connections.entry(ip).or_default();
        if *open >= MAX_CLIENTS_PER_PEER {
            return None;
        }
        *open += 1;
        Some(Self {
            shared: shared.clone(),
            ip,
        })
    }
}

impl Drop for PeerConnection {
    fn drop(&mut self) {
        let mut connections = self
            .shared
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(open) = connections.get_mut(&self.ip) {
            *open -= 1;
            if *open == 0 {
                connections.remove(&self.ip);
            }
        }
    }
}

/// A running front door. Dropping it stops accepting connections.
pub struct FrontDoor {
    local_addr: SocketAddr,
    stop: tokio::sync::watch::Sender<bool>,
}

impl FrontDoor {
    /// Where receivers connect.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

impl Drop for FrontDoor {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

/// Serves on an already bound listener until the returned handle is dropped.
pub fn serve(listener: TcpListener, config: FrontDoorConfig) -> Result<FrontDoor> {
    let local_addr = listener
        .local_addr()
        .map_err(|e| nd_core::NdError::Network(e.to_string()))?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let shared = Arc::new(Shared {
        config,
        guards: Mutex::new(PinGuards::default()),
        connections: Mutex::new(HashMap::new()),
    });
    tokio::spawn(admit_clients(listener, shared, stopped));
    Ok(FrontDoor { local_addr, stop })
}

/// Answers clients until the front door is dropped. That closes the open HTTP
/// sessions too: a keep-alive task would outlive the token it carries.
async fn admit_clients(
    listener: TcpListener,
    shared: Arc<Shared>,
    mut stopped: tokio::sync::watch::Receiver<bool>,
) {
    let mut clients = tokio::task::JoinSet::new();
    loop {
        if *stopped.borrow() {
            break;
        }
        let accepted = tokio::select! {
            biased;
            _ = stopped.changed() => break,
            _ = clients.join_next(), if !clients.is_empty() => continue,
            accepted = listener.accept() => accepted,
        };
        let (stream, peer) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                nd_core::stream_server::after_accept_error(&err).await;
                continue;
            }
        };
        if clients.len() >= MAX_CLIENTS {
            drop(stream);
            continue;
        }
        let Some(connection) = PeerConnection::admit(&shared, peer.ip()) else {
            drop(stream);
            continue;
        };
        clients.spawn(serve_client(stream, peer, connection));
    }
    tracing::debug!("front door closed");
}

async fn serve_client(stream: TcpStream, peer: SocketAddr, connection: PeerConnection) {
    let service = service_fn(|request| handle(connection.shared.clone(), peer, request));
    let mut http = hyper::server::conn::http1::Builder::new();
    http.keep_alive(false)
        .max_buf_size(16 * 1024)
        .timer(TokioTimer::new())
        .header_read_timeout(REQUEST_READ_TIMEOUT);
    let result = tokio::time::timeout(
        CONNECTION_TIMEOUT,
        http.serve_connection(TokioIo::new(stream), service),
    )
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::debug!(%peer, %err, "front door connection failed"),
        Err(_) => tracing::debug!(%peer, "front door connection timed out"),
    }
}

type Reply = Response<Full<Bytes>>;

fn reply(status: StatusCode, body: impl Into<Bytes>) -> Reply {
    Response::builder()
        .status(status)
        .body(Full::new(body.into()))
        .expect("a static response builds")
}

fn not_found() -> Reply {
    reply(StatusCode::NOT_FOUND, "")
}

/// Whether the request's `token` query parameter is the session token.
fn carries_token(request: &Request<Incoming>, token: &str) -> bool {
    request
        .uri()
        .query()
        .and_then(|query| {
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix("token="))
        })
        .is_some_and(|guess| same_secret(guess, token))
}

async fn read_body(request: Request<Incoming>) -> Option<Bytes> {
    let body = request.into_body();
    let limited = http_body_util::Limited::new(body, MAX_BODY_BYTES);
    tokio::time::timeout(REQUEST_READ_TIMEOUT, limited.collect())
        .await
        .ok()?
        .ok()
        .map(|c| c.to_bytes())
}

async fn handle(
    shared: Arc<Shared>,
    peer: SocketAddr,
    request: Request<Incoming>,
) -> std::result::Result<Reply, std::convert::Infallible> {
    let path = request.uri().path().to_string();
    let method = request.method().clone();
    tracing::trace!(%peer, %method, %path, "front door request");

    let response = match (method, path.as_str()) {
        (Method::GET, "/") | (Method::GET, "/index.html") => {
            let mut response = reply(StatusCode::OK, shared.config.page.clone());
            response.headers_mut().insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            response.headers_mut().insert(
                http::header::CACHE_CONTROL,
                HeaderValue::from_static("no-store"),
            );
            response
        }
        // Browsers ask for one on their own; an empty answer keeps their
        // console clean.
        (Method::GET, "/favicon.ico") => reply(StatusCode::NO_CONTENT, ""),
        (Method::POST, "/pin") => check_pin(&shared, peer, request).await,
        (Method::POST, "/whep") => {
            if !carries_token(&request, &shared.config.token) {
                not_found()
            } else {
                forward(&shared, request, "/whep/endpoint").await
            }
        }
        (Method::PATCH | Method::DELETE, path) if path.starts_with("/whep/resource/") => {
            if !carries_token(&request, &shared.config.token) {
                not_found()
            } else {
                let upstream_path = path.to_string();
                forward(&shared, request, &upstream_path).await
            }
        }
        _ => not_found(),
    };
    Ok(response)
}

async fn check_pin(shared: &Shared, peer: SocketAddr, request: Request<Incoming>) -> Reply {
    let locked = shared
        .guards
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .locked(peer.ip(), Instant::now());
    if locked {
        return reply(StatusCode::TOO_MANY_REQUESTS, "");
    }
    let Some(body) = read_body(request).await else {
        return reply(StatusCode::BAD_REQUEST, "");
    };
    // Only surrounding whitespace is ignored. Do not transform arbitrary
    // attacker-controlled text into a valid PIN by discarding its characters.
    let attempt = std::str::from_utf8(&body).unwrap_or_default().trim();
    let mut guards = shared
        .guards
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Checked again after the body read, under the lock that records the
    // attempt, so parallel slow POSTs cannot slip past a lockout.
    let status = record_pin_attempt(
        &mut guards,
        peer.ip(),
        attempt,
        &shared.config.pin,
        Instant::now(),
    );
    if status == StatusCode::OK {
        tracing::info!(%peer, "receiver accepted with the PIN");
        let mut response = reply(status, shared.config.token.clone());
        response.headers_mut().insert(
            http::header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
        return response;
    }
    tracing::debug!(%peer, %status, "PIN request rejected");
    reply(status, "")
}

fn record_pin_attempt(
    guards: &mut PinGuards,
    peer: IpAddr,
    attempt: &str,
    expected: &str,
    now: Instant,
) -> StatusCode {
    if guards.locked(peer, now) {
        return StatusCode::TOO_MANY_REQUESTS;
    }
    if same_secret(attempt, expected) {
        if let Some(guard) = guards.peers.get_mut(&peer) {
            guard.failures = 0;
        }
        return StatusCode::OK;
    }
    if guards.peers.len() >= MAX_TRACKED_PEERS && !guards.peers.contains_key(&peer) {
        guards.peers.retain(|_, guard| guard.locked(now));
    }
    let peer_locked = guards
        .peers
        .entry(peer)
        .or_default()
        .fail(PIN_ATTEMPTS, now);
    let all_locked = guards.all.fail(PIN_ATTEMPTS_ALL, now);
    if peer_locked || all_locked {
        StatusCode::TOO_MANY_REQUESTS
    } else {
        StatusCode::FORBIDDEN
    }
}

/// Forwards one request to the WHEP element on the loopback interface, with the
/// headers WHEP uses: content type, `If-Match` for trickle ICE and, on the way
/// back, the resource `Location`, rewritten to carry the token.
async fn forward(shared: &Shared, request: Request<Incoming>, upstream_path: &str) -> Reply {
    let mut builder = Request::builder()
        .method(request.method().clone())
        .uri(upstream_path)
        .header(http::header::HOST, "127.0.0.1");
    for name in [http::header::CONTENT_TYPE, http::header::IF_MATCH] {
        if let Some(value) = request.headers().get(&name) {
            builder = builder.header(name, value);
        }
    }
    let Some(body) = read_body(request).await else {
        return reply(StatusCode::BAD_REQUEST, "");
    };

    let upstream = ask_upstream(shared.config.whep_port, builder, body);
    match tokio::time::timeout(UPSTREAM_TIMEOUT, upstream).await {
        Ok(Ok(answer)) => reply_from_upstream(answer, &shared.config.token),
        Ok(Err(err)) => {
            tracing::warn!(%err, "the WHEP element did not answer");
            reply(StatusCode::BAD_GATEWAY, "")
        }
        Err(_) => {
            tracing::warn!("the WHEP element timed out");
            reply(StatusCode::GATEWAY_TIMEOUT, "")
        }
    }
}

/// Sends `body` to the element on loopback `port` and reads its whole answer.
async fn ask_upstream(
    port: u16,
    builder: http::request::Builder,
    body: Bytes,
) -> std::result::Result<Response<Bytes>, String> {
    let stream = connect_upstream(port).await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| format!("handshake: {e}"))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = builder
        .body(Full::new(body))
        .map_err(|e| format!("request: {e}"))?;
    let (head, body) = sender
        .send_request(request)
        .await
        .map_err(|e| format!("send: {e}"))?
        .into_parts();
    let body = http_body_util::Limited::new(body, MAX_BODY_BYTES)
        .collect()
        .await
        .map_err(|e| format!("body: {e}"))?
        .to_bytes();
    Ok(Response::from_parts(head, body))
}

/// What the receiver is told of the element's `answer`.
fn reply_from_upstream(answer: Response<Bytes>, token: &str) -> Reply {
    let (head, body) = answer.into_parts();
    let mut response = reply(head.status, body);
    if let Some(value) = head.headers.get(http::header::CONTENT_TYPE) {
        response
            .headers_mut()
            .insert(http::header::CONTENT_TYPE, value.clone());
    }
    if let Some(value) = head.headers.get(http::header::LOCATION) {
        // `/whep/resource/<id>` → `/whep/resource/<id>?token=…`; anything
        // else would leave the browser a resource it cannot reach.
        let with_token = value
            .to_str()
            .ok()
            .filter(|path| {
                path.starts_with('/') && !path.starts_with("//") && !path.contains(['?', '#'])
            })
            .and_then(|path| HeaderValue::from_str(&format!("{path}?token={token}")).ok());
        let Some(with_token) = with_token else {
            tracing::warn!(location = ?value, "the WHEP element answered an unusual Location");
            return reply(StatusCode::BAD_GATEWAY, "");
        };
        response
            .headers_mut()
            .insert(http::header::LOCATION, with_token);
    }
    response
}

/// Connects to the element, retrying while it is still coming up.
async fn connect_upstream(port: u16) -> std::result::Result<TcpStream, String> {
    let deadline = tokio::time::Instant::now() + UPSTREAM_STARTUP;
    loop {
        match TcpStream::connect(("127.0.0.1", port)).await {
            Ok(stream) => return Ok(stream),
            Err(err) if tokio::time::Instant::now() < deadline => {
                tracing::trace!(%err, "WHEP element not up yet; retrying");
                tokio::time::sleep(UPSTREAM_RETRY).await;
            }
            Err(err) => return Err(format!("connect: {err}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn door(pin: &str, whep_port: u16) -> FrontDoor {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        serve(
            listener,
            FrontDoorConfig {
                pin: pin.into(),
                token: "feedface".into(),
                whep_port,
                page: "<html>page</html>".into(),
            },
        )
        .unwrap()
    }

    async fn request(addr: SocketAddr, raw: &str) -> (u16, String, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(raw.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf).to_string();
        let status: u16 = text
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let (headers, body) = text.split_once("\r\n\r\n").unwrap_or(("", ""));
        (status, headers.to_string(), body.to_string())
    }

    fn post(path: &str, content_type: &str, body: &str) -> String {
        format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn only_the_page_is_served() {
        let door = door("1234", 1).await;
        let (status, headers, body) = request(
            door.local_addr(),
            "GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        assert!(headers.contains("text/html"));
        assert_eq!(body, "<html>page</html>");
        for path in [
            "/secret",
            "/whep",
            "/whep?token=wrong",
            "/whep/resource/abc",
        ] {
            let (status, _, _) = request(
                door.local_addr(),
                &format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"),
            )
            .await;
            assert_eq!(status, 404, "{path}");
        }
        let (status, _, _) =
            request(door.local_addr(), &post("/whep", "application/sdp", "v=0")).await;
        assert_eq!(
            status, 404,
            "media without a token must look like nothing is here"
        );
    }

    #[tokio::test]
    async fn wrong_pins_lock_the_door() {
        let door = door("4321", 1).await;
        let (status, _, _) = request(door.local_addr(), &post("/pin", "text/plain", "1111")).await;
        assert_eq!(status, 403);
        let (status, _, body) =
            request(door.local_addr(), &post("/pin", "text/plain", " 4321\n")).await;
        assert_eq!(status, 200);
        assert_eq!(body, "feedface");
        for _ in 0..PIN_ATTEMPTS {
            request(door.local_addr(), &post("/pin", "text/plain", "0000")).await;
        }
        let (status, _, _) = request(door.local_addr(), &post("/pin", "text/plain", "4321")).await;
        assert_eq!(
            status, 429,
            "even the right PIN waits while the door is locked"
        );
    }

    /// Stands in for the WHEP element: its port, and the one request it gets,
    /// answered with `answer`.
    async fn element(answer: String) -> (u16, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 8192];
            let read = stream.read(&mut request).await.unwrap();
            stream.write_all(answer.as_bytes()).await.unwrap();
            String::from_utf8(request[..read].to_vec()).unwrap()
        });
        (port, asked)
    }

    #[tokio::test]
    async fn forwarded_location_carries_token() {
        let (whep_port, asked) = element(
            "HTTP/1.1 201 Created\r\nContent-Type: application/sdp\r\n\
             Location: /whep/resource/abc\r\nContent-Length: 10\r\n\r\nv=0 answer"
                .into(),
        )
        .await;
        let door = door("1234", whep_port).await;
        let (status, headers, body) = request(
            door.local_addr(),
            &post("/whep?token=feedface", "application/sdp", "v=0 offer"),
        )
        .await;
        let asked = asked.await.unwrap();
        assert!(asked.starts_with("POST /whep/endpoint HTTP/1.1"), "{asked}");
        assert!(asked.contains("content-type: application/sdp"), "{asked}");
        assert!(asked.ends_with("v=0 offer"), "{asked}");
        assert_eq!(status, 201);
        assert!(
            headers.contains("location: /whep/resource/abc?token=feedface"),
            "{headers}"
        );
        assert!(
            headers.contains("content-type: application/sdp"),
            "{headers}"
        );
        assert_eq!(body, "v=0 answer");
    }

    /// Trickle ICE, and a browser that leaves.
    #[tokio::test]
    async fn resource_requests_reach_the_element() {
        for (method, body) in [("PATCH", "a=candidate"), ("DELETE", "")] {
            let (whep_port, asked) = element("HTTP/1.1 204 No Content\r\n\r\n".into()).await;
            let door = door("1234", whep_port).await;
            let sent = format!(
                "{method} /whep/resource/abc?token=feedface HTTP/1.1\r\nHost: x\r\n\
                 If-Match: \"tag\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let (status, ..) = request(door.local_addr(), &sent).await;
            assert_eq!(status, 204, "{method}");
            let asked = asked.await.unwrap();
            assert!(
                asked.starts_with(&format!("{method} /whep/resource/abc HTTP/1.1")),
                "{asked}"
            );
            assert!(asked.contains("if-match: \"tag\""), "{asked}");
            assert!(asked.ends_with(&format!("\r\n\r\n{body}")), "{asked}");
        }
    }

    #[tokio::test]
    async fn unusual_location_is_bad_gateway() {
        for location in [
            "/whep/resource/abc?id=1",
            "/whep/resource/abc#x",
            "http://192.168.1.9/whep/resource/abc",
            "//192.168.1.9/whep/resource/abc",
            "whep/resource/abc",
            "/whep/resource/\u{e9}",
        ] {
            let (whep_port, _) = element(format!(
                "HTTP/1.1 201 Created\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n"
            ))
            .await;
            let door = door("1234", whep_port).await;
            let (status, headers, _) = request(
                door.local_addr(),
                &post("/whep?token=feedface", "application/sdp", "v=0 offer"),
            )
            .await;
            assert_eq!(status, 502, "{location}: {headers}");
        }
    }

    #[tokio::test]
    async fn one_address_gets_a_share() {
        let door = door("1234", 1).await;
        let page = "GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
        let mut held = Vec::new();
        for _ in 0..MAX_CLIENTS_PER_PEER {
            let mut stream = TcpStream::connect(door.local_addr()).await.unwrap();
            stream.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
            held.push(stream);
        }
        // Refused at accept: closed unread, so the client may see a reset.
        let mut refused = TcpStream::connect(door.local_addr()).await.unwrap();
        let _ = refused.write_all(page.as_bytes()).await;
        let mut answer = Vec::new();
        let _ = refused.read_to_end(&mut answer).await;
        assert!(answer.is_empty(), "a connection past the share was served");

        drop(held.pop());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (status, _, _) = request(door.local_addr(), page).await;
            if status == 200 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "a closed connection kept its slot"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn clients_and_bodies_are_bounded() {
        let door = door("1234", 1).await;
        let from = |host: u8| {
            let addr = door.local_addr();
            async move {
                let socket = tokio::net::TcpSocket::new_v4().unwrap();
                socket
                    .bind(SocketAddr::from(([127, 0, 0, host], 0)))
                    .unwrap();
                socket.connect(addr).await.unwrap()
            }
        };
        let oversized = post("/pin", "text/plain", &" ".repeat(MAX_BODY_BYTES + 1));
        let (status, _, _) = request(door.local_addr(), &oversized).await;
        assert_eq!(status, 400);

        let mut held = Vec::new();
        for host in 0..MAX_CLIENTS / MAX_CLIENTS_PER_PEER {
            for _ in 0..MAX_CLIENTS_PER_PEER {
                let mut client = from(10 + host as u8).await;
                client.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
                held.push(client);
            }
        }
        // Refused at accept: closed unread, so the client may see a reset.
        let mut refused = from(200).await;
        let _ = refused
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
            .await;
        let mut answer = Vec::new();
        let _ = refused.read_to_end(&mut answer).await;
        assert!(answer.is_empty(), "a client past the limit was served");
    }

    /// Clients that hold a connection without finishing a request, before and
    /// after its headers, would otherwise keep browsers out.
    #[tokio::test(start_paused = true)]
    async fn silent_clients_are_let_go() {
        let door = door("1234", 1).await;
        for sent in [
            "GET / HTTP/1.1\r\n",
            "POST /pin HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\n\r\n12",
        ] {
            let mut client = TcpStream::connect(door.local_addr()).await.unwrap();
            client.write_all(sent.as_bytes()).await.unwrap();
            let connected = tokio::time::Instant::now();
            let _ = client.read_to_end(&mut Vec::new()).await;
            let held = connected.elapsed().as_secs();
            assert_eq!(held, REQUEST_READ_TIMEOUT.as_secs(), "{sent}");
        }
    }

    #[tokio::test]
    async fn whep_needs_the_token() {
        // Without the token the PIN hands out, the stream is not there at all.
        let door = door("1234", 1).await;
        for raw in [
            post("/whep", "application/sdp", "v=0"),
            post("/whep?token=deadbeef", "application/sdp", "v=0"),
            post("/whep?token=feedfac", "application/sdp", "v=0"),
            "PATCH /whep/resource/abc?token=deadbeef HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
            "DELETE /whep/resource/abc HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".into(),
        ] {
            let (status, _, _) = request(door.local_addr(), &raw).await;
            assert_eq!(status, 404, "{raw}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn absent_element_is_bad_gateway() {
        // Bound and never listening: no other program can answer there.
        let absent = tokio::net::TcpSocket::new_v4().unwrap();
        absent.bind(([127, 0, 0, 1], 0).into()).unwrap();
        let door = door("1234", absent.local_addr().unwrap().port()).await;
        let (status, _, _) = request(
            door.local_addr(),
            &post("/whep?token=feedface", "application/sdp", "v=0"),
        )
        .await;
        assert_eq!(status, 502);
    }

    const PEER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 20));

    fn peer(last: u8) -> IpAddr {
        IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, last))
    }

    #[test]
    fn parallel_attempt_respects_lockout() {
        let now = Instant::now();
        let mut guards = PinGuards::default();
        // Bodies whose reads started before the lockout.
        for _ in 0..PIN_ATTEMPTS {
            record_pin_attempt(&mut guards, PEER, "0000", "1234", now);
        }
        for _ in 0..100 {
            assert_eq!(
                record_pin_attempt(&mut guards, PEER, "1234", "1234", now),
                StatusCode::TOO_MANY_REQUESTS
            );
        }
        assert_eq!(
            record_pin_attempt(&mut guards, PEER, "1234", "1234", now + PIN_LOCKOUT),
            StatusCode::OK
        );
    }

    #[test]
    fn first_lockout_is_the_guessers_own() {
        let now = Instant::now();
        let mut guards = PinGuards::default();
        for _ in 0..PIN_ATTEMPTS {
            record_pin_attempt(&mut guards, peer(66), "0000", "1234", now);
        }
        assert_eq!(
            record_pin_attempt(&mut guards, peer(66), "1234", "1234", now),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            record_pin_attempt(&mut guards, PEER, "1234", "1234", now),
            StatusCode::OK
        );
    }

    #[test]
    fn many_guessers_lock_everyone() {
        let now = Instant::now();
        let mut guards = PinGuards::default();
        for attempt in 0..PIN_ATTEMPTS_ALL {
            let from = peer(100 + (attempt / (PIN_ATTEMPTS - 1)) as u8);
            record_pin_attempt(&mut guards, from, "0000", "1234", now);
            // Someone who has the PIN gives the others no more attempts.
            if attempt == PIN_ATTEMPTS {
                record_pin_attempt(&mut guards, PEER, "1234", "1234", now);
            }
        }
        assert_eq!(
            record_pin_attempt(&mut guards, PEER, "1234", "1234", now),
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[test]
    fn remembered_guessers_are_bounded() {
        let now = Instant::now();
        let mut guards = PinGuards::default();
        for _ in 0..PIN_ATTEMPTS {
            record_pin_attempt(&mut guards, peer(66), "0000", "1234", now);
        }
        for host in 0..2 * MAX_TRACKED_PEERS as u32 {
            let from = IpAddr::V4(std::net::Ipv4Addr::from_bits(0x0a00_0000 + host));
            // The shared lockout would refuse the attempt before it is counted.
            guards.all = PinGuard::default();
            record_pin_attempt(&mut guards, from, "0000", "1234", now);
            assert!(guards.peers.len() <= MAX_TRACKED_PEERS);
        }
        assert!(guards.locked(peer(66), now), "forgotten while locked out");
    }

    #[test]
    fn lockout_doubles_up_to_ceiling() {
        let mut now = Instant::now();
        let mut guards = PinGuards::default();
        let lock = |guards: &mut PinGuards, now: Instant| {
            for _ in 0..PIN_ATTEMPTS {
                record_pin_attempt(guards, PEER, "0000", "1234", now);
            }
            guards.peers[&PEER].locked_until.unwrap() - now
        };
        assert_eq!(lock(&mut guards, now), PIN_LOCKOUT);
        now += PIN_LOCKOUT;
        assert_eq!(lock(&mut guards, now), PIN_LOCKOUT * 2);
        now += PIN_LOCKOUT * 2;
        // Someone else joining does not hand an attacker short lockouts again.
        assert_eq!(
            record_pin_attempt(&mut guards, PEER, "1234", "1234", now),
            StatusCode::OK
        );
        assert_eq!(lock(&mut guards, now), PIN_LOCKOUT * 4);
        for _ in 0..20 {
            now += PIN_LOCKOUT_MAX;
            lock(&mut guards, now);
        }
        assert_eq!(lock(&mut guards, now + PIN_LOCKOUT_MAX), PIN_LOCKOUT_MAX);
    }

    #[tokio::test]
    async fn pin_keeps_embedded_letters() {
        let door = door("1234", 1).await;
        let (status, _, _) =
            request(door.local_addr(), &post("/pin", "text/plain", "a1b2c3d4")).await;
        assert_eq!(status, 403);
    }

    #[tokio::test]
    async fn dropping_door_closes_partial_request() {
        let door = door("1234", 1).await;
        let mut stream = TcpStream::connect(door.local_addr()).await.unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(door);
        let mut response = Vec::new();
        let ended =
            tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut response)).await;
        assert!(
            ended.is_ok(),
            "a request survived the publication's shutdown"
        );
    }
}
