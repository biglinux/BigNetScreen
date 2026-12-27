//! Integration with the system's network services over D-Bus.
//!
//! - NetworkManager: Wi-Fi Direct discovery and groups for Miracast
//!   ([`p2p`]), and the LAN addresses DLNA discovery binds to.
//! - firewalld: the WFD ports, opened on the zone of the interface that
//!   reaches the sink for the length of a session ([`firewall`]).
//! - The receiver round trip shown while streaming ([`probe`]).
//! - NetworkManager's D-Bus interfaces and LAN addresses, shared by the
//!   above (`networkmanager`).
//! - The LAN behind the default route, where NetworkManager does not manage
//!   it, and the interface that leads to an address ([`default_route`]).
//!
//! The system bus is unavailable under Flatpak, so the D-Bus parts degrade to
//! errors or no-ops there.

pub mod default_route;
pub mod firewall;
mod networkmanager;
pub mod p2p;
pub mod probe;

/// Did the call fail because no one owns the service's bus name? zbus proxies
/// are lazy, so a missing service only shows up on the first call.
fn is_service_absent(err: &zbus::Error) -> bool {
    is_reply_named(
        err,
        &[
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NameHasNoOwner",
        ],
    )
}

/// Is `err` an error reply named one of `names`? zbus reports the names that
/// `zbus::fdo::Error` defines as `Error::FDO`, and every other one as `Error::MethodError`.
fn is_reply_named(err: &zbus::Error, names: &[&str]) -> bool {
    match err {
        zbus::Error::MethodError(name, _, _) => names.contains(&name.as_str()),
        zbus::Error::FDO(error) => names.contains(&zbus::DBusError::name(error).as_str()),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    /// A bus of two: the connection the code under test gets, and the one
    /// that answers it with the objects `serve` adds.
    pub(crate) async fn stand_in_bus(
        serve: impl FnOnce(zbus::connection::Builder<'static>) -> zbus::connection::Builder<'static>,
    ) -> (zbus::Connection, zbus::Connection) {
        use zbus::connection::Builder;
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let service = Builder::unix_stream(theirs)
            .server(zbus::Guid::generate())
            .p2p();
        let client = Builder::unix_stream(ours).p2p();
        futures::try_join!(client.build(), serve(service).build()).unwrap()
    }

    /// A D-Bus error reply named `name`, as a proxy call returns it.
    pub(crate) fn method_error(name: &str) -> zbus::Error {
        let call = zbus::Message::method_call("/", "Call").build(&()).unwrap();
        zbus::Message::error(&call.header(), name)
            .build(&("detail",))
            .unwrap()
            .into()
    }
}
