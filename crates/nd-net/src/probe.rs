//! Measuring the link to a receiver: the time to open a TCP connection to the
//! port it already listens on (the Cast control port, the WFD RTSP port).
//!
//! An ICMP echo needs raw sockets, a capability this program does not ask for.
//! The handshake crosses the same radio as the video and the same firmware
//! answers it, so a saturated receiver shows up as slow.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use tokio::net::TcpStream;

/// How long to wait before calling the receiver unreachable. One that is only
/// busy, on a congested channel, still answers within it.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Times one TCP handshake to `endpoint`. `None` means no answer within
/// `PROBE_TIMEOUT` or a refused connection.
pub async fn round_trip(endpoint: SocketAddr) -> Option<Duration> {
    let started = Instant::now();
    let connected = tokio::time::timeout(PROBE_TIMEOUT, TcpStream::connect(endpoint)).await;
    match connected {
        Ok(Ok(stream)) => {
            let elapsed = started.elapsed();
            // Some firmware limits how many connections it accepts.
            drop(stream);
            Some(elapsed)
        }
        Ok(Err(err)) => {
            tracing::debug!(%endpoint, %err, "the receiver refused the probe");
            None
        }
        Err(_) => {
            tracing::debug!(%endpoint, "the receiver did not answer the probe");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn closed_port_fails_fast() {
        // Nothing listens on port 1, so the refusal is immediate.
        let endpoint: SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert_eq!(round_trip(endpoint).await, None);
    }

    #[tokio::test]
    async fn a_listening_port_is_measured() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // Accepts one connection so the handshake completes.
            let _ = listener.accept().await;
        });
        let measured = round_trip(endpoint).await;
        assert!(measured.is_some(), "a listening port must be reachable");
        assert!(
            measured.unwrap() < PROBE_TIMEOUT,
            "loopback cannot take longer than the timeout"
        );
    }
}
