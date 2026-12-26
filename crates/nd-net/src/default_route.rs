//! This computer's place on its networks, from the kernel's IPv4 routes: the
//! LAN the default route leaves through, the one to search where
//! NetworkManager does not manage it, and the interface an address is used on.

use std::cmp::Reverse;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;

/// `RTF_UP` and `RTF_GATEWAY`.
const UP_THROUGH_GATEWAY: u32 = 0x3;
/// `ARPHRD_ETHER`: Ethernet, Wi-Fi, bridges and phone tethers. A `tun`,
/// WireGuard or PPP link has a type of its own.
const ETHERNET: &str = "1";

/// This computer's address on the LAN its default route leaves through.
/// `None` without one: a VPN's default route is passed over.
pub fn lan_address() -> Option<Ipv4Addr> {
    let table = route_table()?;
    let routes = parse_routes(&table);
    let default = default_route(&routes, is_lan)?;
    match nd_core::stream_server::local_ip_towards(IpAddr::V4(default.gateway)) {
        Ok(IpAddr::V4(ip)) if is_on_link(&routes, default.interface, ip) => Some(ip),
        _ => None,
    }
}

/// The interface the kernel reaches the network of `ip` through, one of this
/// computer's addresses. `None` for an IPv6 one, or one with no network of its
/// own.
pub fn interface_of(ip: IpAddr) -> Option<String> {
    let IpAddr::V4(ip) = ip else {
        return None;
    };
    let table = route_table()?;
    on_link_interface(&parse_routes(&table), ip).map(str::to_string)
}

fn route_table() -> Option<String> {
    std::fs::read_to_string("/proc/net/route")
        .inspect_err(|err| tracing::debug!(%err, "could not read the route table"))
        .ok()
}

fn parse_routes(table: &str) -> Vec<Route<'_>> {
    table.lines().skip(1).filter_map(Route::parse).collect()
}

/// One line of `/proc/net/route`.
#[derive(Debug, PartialEq, Eq)]
struct Route<'a> {
    interface: &'a str,
    destination: Ipv4Addr,
    gateway: Ipv4Addr,
    flags: u32,
    metric: u32,
    mask: Ipv4Addr,
}

impl<'a> Route<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [
            interface,
            destination,
            gateway,
            flags,
            _,
            _,
            metric,
            mask,
            ..,
        ] = fields[..]
        else {
            return None;
        };
        // The kernel prints a network-order word as a number of this machine.
        let address = |hex| {
            Some(Ipv4Addr::from(
                u32::from_str_radix(hex, 16).ok()?.to_ne_bytes(),
            ))
        };
        Some(Self {
            interface,
            destination: address(destination)?,
            gateway: address(gateway)?,
            flags: u32::from_str_radix(flags, 16).ok()?,
            metric: metric.parse().ok()?,
            mask: address(mask)?,
        })
    }
}

fn default_route<'a>(
    routes: &'a [Route<'a>],
    is_lan: impl Fn(&str) -> bool,
) -> Option<&'a Route<'a>> {
    routes
        .iter()
        .filter(|route| route.mask.is_unspecified() && route.destination.is_unspecified())
        .filter(|route| route.flags & UP_THROUGH_GATEWAY == UP_THROUGH_GATEWAY)
        .filter(|route| is_lan(route.interface))
        .min_by_key(|route| route.metric)
}

/// Whether `ip` belongs to a network directly on `interface`. A VPN that
/// routes by policy, outside this table, can claim even the LAN's gateway and
/// answer with an address of its own.
fn is_on_link(routes: &[Route], interface: &str, ip: Ipv4Addr) -> bool {
    on_link(routes, ip).any(|route| route.interface == interface)
}

/// The interface the kernel reaches `ip`'s network through: the narrowest
/// route's, then the lowest metric's.
fn on_link_interface<'a>(routes: &[Route<'a>], ip: Ipv4Addr) -> Option<&'a str> {
    on_link(routes, ip)
        .min_by_key(|route| (Reverse(route.mask), route.metric))
        .map(|route| route.interface)
}

/// The routes to networks that hold `ip` with no gateway in between.
fn on_link<'r, 'a>(routes: &'r [Route<'a>], ip: Ipv4Addr) -> impl Iterator<Item = &'r Route<'a>> {
    routes.iter().filter(move |route| {
        route.gateway.is_unspecified()
            && !route.mask.is_unspecified()
            && ip & route.mask == route.destination
    })
}

fn is_lan(interface: &str) -> bool {
    is_lan_device(&Path::new("/sys/class/net").join(interface))
}

/// An Ethernet link that no program made: a `tap` VPN is one too, and says so
/// with `tun_flags`.
fn is_lan_device(device: &Path) -> bool {
    std::fs::read_to_string(device.join("type")).is_ok_and(|kind| kind.trim() == ETHERNET)
        && !device.join("tun_flags").exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line as the kernel prints it, from
    /// `(interface, destination, gateway, metric, mask)`.
    fn line((interface, to, via, metric, mask): (&str, [u8; 4], [u8; 4], u32, [u8; 4])) -> String {
        let hex = |address: [u8; 4]| format!("{:08X}", u32::from_ne_bytes(address));
        let flags = if via == [0; 4] { "0001" } else { "0003" };
        let (to, via, mask) = (hex(to), hex(via), hex(mask));
        format!("{interface}\t{to}\t{via}\t{flags}\t0\t0\t{metric}\t{mask}\t0\t0\t0  ")
    }

    const ANY: [u8; 4] = [0; 4];

    #[test]
    fn default_route_skips_the_vpn() {
        let lines = [
            ("docker0", [172, 17, 0, 0], ANY, 0, [255, 255, 0, 0]),
            ("tun0", ANY, [10, 8, 0, 1], 50, ANY),
            ("wlan0", ANY, [192, 168, 1, 254], 600, ANY),
            ("bnep0", ANY, [192, 168, 44, 1], 100, ANY),
            ("bnep0", [192, 168, 44, 0], ANY, 100, [255, 255, 255, 0]),
        ]
        .map(line);
        let routes: Vec<Route> = lines.iter().filter_map(|line| Route::parse(line)).collect();
        assert_eq!(routes.len(), lines.len());
        let chosen = default_route(&routes, |interface| interface != "tun0").unwrap();
        assert_eq!(chosen.interface, "bnep0", "the lowest metric");
        assert_eq!(chosen.gateway, Ipv4Addr::new(192, 168, 44, 1));
        assert_eq!(
            default_route(&routes, |interface| interface == "docker0"),
            None
        );

        let on_link = |interface, ip: [u8; 4]| is_on_link(&routes, interface, ip.into());
        assert!(on_link("bnep0", [192, 168, 44, 5]));
        assert!(!on_link("bnep0", [10, 8, 0, 2]), "the VPN's address");
        assert!(!on_link("docker0", [192, 168, 44, 5]));
    }

    #[test]
    fn address_belongs_to_the_interface_in_use() {
        let lan = [192, 168, 1, 0];
        let lines = [
            ("tun0", [192, 168, 0, 0], ANY, 50, [255, 255, 0, 0]),
            ("wlan0", lan, ANY, 600, [255, 255, 255, 0]),
            ("eth0", lan, ANY, 100, [255, 255, 255, 0]),
            ("eth0", ANY, [192, 168, 1, 254], 100, ANY),
        ]
        .map(line);
        let routes: Vec<Route> = lines.iter().filter_map(|line| Route::parse(line)).collect();
        let interface = |ip: [u8; 4]| on_link_interface(&routes, ip.into());
        assert_eq!(interface([192, 168, 1, 41]), Some("eth0"));
        assert_eq!(interface([192, 168, 7, 2]), Some("tun0"));
        assert_eq!(interface([10, 0, 0, 2]), None, "only through a gateway");
    }

    #[test]
    fn malformed_route_lines_are_skipped() {
        for malformed in ["", "eth0", "eth0 0 0 3 0 0 x 0", "eth0 0 zz 3 0 0 0 0"] {
            assert_eq!(Route::parse(malformed), None, "{malformed:?}");
        }
    }

    /// The types are the kernel's `ARPHRD_*` (`linux/if_arp.h`).
    #[test]
    fn tunnels_are_no_lan() {
        let root = std::env::temp_dir().join(format!("bns-net-{}", std::process::id()));
        for (name, kind, tun_flags, lan) in [
            ("wlan0", "1\n", None, true),
            ("tun0", "65534\n", Some("0x1001\n"), false),
            ("wg0", "65534\n", None, false),
            ("ppp0", "512\n", None, false),
            ("tap0", "1\n", Some("0x1002\n"), false),
        ] {
            let device = root.join(name);
            std::fs::create_dir_all(&device).unwrap();
            std::fs::write(device.join("type"), kind).unwrap();
            if let Some(tun_flags) = tun_flags {
                std::fs::write(device.join("tun_flags"), tun_flags).unwrap();
            }
            assert_eq!(is_lan_device(&device), lan, "{name}");
        }
        assert!(!is_lan_device(&root.join("gone")));
        std::fs::remove_dir_all(root).unwrap();
    }
}
