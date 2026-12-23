//! Addresses, ports and secrets for a published session.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use nd_core::{NdError, Result};
use nd_net::p2p::LanAddresses;

/// How long NetworkManager gets to list this computer's addresses.
const NETWORK_MANAGER_TIMEOUT: Duration = Duration::from_secs(2);

/// The ports tried for the front door, in order.
///
/// A fixed, short port is part of the address the person types on a TV
/// remote; those after the first only exist so a busy machine still works.
pub const PORTS: [u16; 6] = [8080, 8081, 8082, 8083, 8084, 8085];

/// The address of this machine on the network the receivers are on.
///
/// NetworkManager's list leaves out VPNs, which carry the default route on
/// some machines but no television. Where it lists several, the one the
/// outside world is reached from is the likelier, and then the first, which
/// has a gateway where any has; where it is absent, the route alone decides.
pub async fn lan_ip() -> Result<IpAddr> {
    let route = route_ip();
    let mut lan = LanAddresses::default();
    let listed = match tokio::time::timeout(NETWORK_MANAGER_TIMEOUT, lan.read()).await {
        Ok(Ok(listed)) => listed,
        Ok(Err(err)) => {
            tracing::debug!(%err, "no address list from NetworkManager");
            Vec::new()
        }
        Err(_) => {
            tracing::warn!("NetworkManager did not list the addresses in time");
            Vec::new()
        }
    };
    shareable(route, &listed)
        .ok_or_else(|| NdError::Network("this computer is not connected to a network".into()))
}

fn shareable(route: Option<IpAddr>, listed: &[Ipv4Addr]) -> Option<IpAddr> {
    route
        .filter(|ip| listed.iter().any(|listed| IpAddr::V4(*listed) == *ip))
        .or_else(|| listed.first().copied().map(IpAddr::V4))
        .or(route)
}

/// The address the outside world is reached from. A "connected" UDP socket
/// sends nothing but makes the kernel choose the route, and with it the
/// source address.
fn route_ip() -> Option<IpAddr> {
    // Well-known public addresses; only routing is consulted, never contacted.
    for probe in [
        Ipv4Addr::new(1, 1, 1, 1),
        Ipv4Addr::new(8, 8, 8, 8),
        Ipv4Addr::new(192, 168, 1, 1),
    ] {
        if let Ok(ip) = nd_core::stream_server::local_ip_towards(IpAddr::V4(probe))
            && !ip.is_loopback()
            && !ip.is_unspecified()
        {
            return Some(ip);
        }
    }
    None
}

/// A free TCP port on the loopback interface, for the WHEP element behind the
/// front door.
///
/// The port is released before being handed back, so another process could
/// in theory take it in between; the element then fails to bind and the
/// session reports it, rather than silently serving nothing.
pub fn free_loopback_port() -> Result<u16> {
    let listener =
        std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(NdError::network)?;
    Ok(listener.local_addr().map_err(NdError::network)?.port())
}

/// Binds the front door on `ip`, on the first free port of [`PORTS`].
pub async fn bind_front_door(ip: IpAddr) -> Result<tokio::net::TcpListener> {
    let mut last = None;
    for port in PORTS {
        match tokio::net::TcpListener::bind(SocketAddr::new(ip, port)).await {
            Ok(listener) => return Ok(listener),
            Err(err) => last = Some(err),
        }
    }
    Err(NdError::Network(format!(
        "no free port for the web page between {} and {}: {}",
        PORTS[0],
        PORTS[PORTS.len() - 1],
        last.map(|e| e.to_string()).unwrap_or_default()
    )))
}

/// A four-digit PIN, uniformly distributed.
pub fn random_pin() -> Result<String> {
    // Rejection sampling keeps every PIN equally likely: a plain modulo of a
    // 16-bit value would favour the low ones.
    loop {
        let mut bytes = [0u8; 2];
        nd_core::secret::random_bytes(&mut bytes)?;
        let value = u16::from_le_bytes(bytes);
        if value < 60_000 {
            return Ok(format!("{:04}", value % 10_000));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_is_on_the_lan_address() {
        let ip = |last| Ipv4Addr::new(192, 168, 1, last);
        let vpn = Some(IpAddr::V4(Ipv4Addr::new(10, 8, 0, 2)));
        assert_eq!(shareable(vpn, &[ip(20)]), Some(ip(20).into()));
        assert_eq!(shareable(None, &[ip(20)]), Some(ip(20).into()));
        assert_eq!(
            shareable(Some(ip(30).into()), &[ip(20), ip(30)]),
            Some(ip(30).into())
        );
        assert_eq!(shareable(vpn, &[]), vpn);
        assert_eq!(shareable(None, &[]), None);
    }

    #[test]
    fn pins_have_four_digits() {
        for _ in 0..50 {
            let pin = random_pin().unwrap();
            assert_eq!(pin.len(), 4, "{pin}");
            assert!(pin.bytes().all(|b| b.is_ascii_digit()), "{pin}");
        }
    }
}
