//! Casting to DLNA/UPnP renderers: the televisions that predate Chromecast.
//!
//! [`ssdp`] finds the renderer, and [`upnp`] fetches its description, which
//! gives the name and the AVTransport control URL. [`avtransport`] tells the
//! television to open the stream's URL. The transport stream, the HTTP server
//! and the socket handover are the Cast fallback's: [`nd_core::stream_server`]
//! and [`nd_core::pipeline::ts_http_pipeline_description`].
//!
//! [`session`] runs one transmission, and [`renderer`] is a device that plays a
//! file itself. See `docs/dlna.md` for what a television needs and the delay to
//! expect.

pub mod avtransport;
#[cfg(test)]
mod fake_renderer;
pub mod renderer;
pub mod session;
pub mod ssdp;
pub mod upnp;

use std::net::IpAddr;

use async_trait::async_trait;

use nd_core::capture::CaptureSource;
use nd_core::sink::{SessionSlot, Sink, SinkInfo, SinkKind, SinkState, SinkStatus, sanitize_name};
use nd_core::{NdError, Result};

use crate::ssdp::Announcement;
use crate::upnp::{Endpoint, Service};

pub use ssdp::DlnaProvider;

/// One discovered renderer.
pub struct DlnaSink {
    info: SinkInfo,
    /// The description URL it announced, kept so a sweep can tell a device
    /// that merely re-announced from one that actually moved.
    location: String,
    /// Where `AVTransport` is driven, and in which version.
    control: Service,
    /// `RenderingControl` and `ConnectionManager`, when it announced them.
    rendering_control: Option<Service>,
    connection_manager: Option<Service>,
    address: IpAddr,
    status: SinkStatus,
    session: SessionSlot,
}

impl DlnaSink {
    /// Fetches a renderer's description and builds a sink from it. SSDP answers
    /// come from anything that speaks UPnP; a device that cannot be played to
    /// is refused here and never listed.
    ///
    /// # Errors
    ///
    /// The device does not answer with its description, or lists no usable
    /// AVTransport service.
    pub async fn describe(announcement: &Announcement) -> Result<Self> {
        let location = Endpoint::parse(&announcement.location).ok_or_else(|| {
            NdError::Protocol("the renderer announced an unusable address".into())
        })?;
        let description = upnp::describe(&location).await?;

        let service = |name| Service::find(&description, &location, name);
        let control = service(avtransport::SERVICE).ok_or_else(|| {
            NdError::Unsupported("the device has no usable AVTransport service to drive".into())
        })?;
        let rendering_control = service(renderer::RENDERING_CONTROL);
        let connection_manager = service(renderer::CONNECTION_MANAGER);

        // Off the network and straight into a label, so it is sanitized like
        // every other announced name.
        let display_name = sanitize_name(
            &upnp::tag_text(&description, "friendlyName").unwrap_or("DLNA renderer".into()),
        );

        Ok(Self {
            info: SinkInfo {
                // The USN, not the address: a television that comes back on a
                // new DHCP lease is the same television.
                id: announcement.usn.clone(),
                display_name,
                kind: SinkKind::Dlna,
                address: Some(location.addr.ip().to_string()),
            },
            location: announcement.location.clone(),
            address: location.addr.ip(),
            control,
            rendering_control,
            connection_manager,
            status: SinkStatus::new(),
            session: SessionSlot::default(),
        })
    }

    /// The description URL this sink was built from.
    pub fn location(&self) -> &str {
        &self.location
    }
}

#[async_trait]
impl Sink for DlnaSink {
    fn info(&self) -> SinkInfo {
        self.info.clone()
    }

    fn control_endpoint(&self) -> Option<std::net::SocketAddr> {
        Some(self.control.endpoint.addr)
    }

    fn upnp_renderer(&self) -> Option<nd_core::sink::UpnpRenderer> {
        Some(nd_core::sink::UpnpRenderer {
            address: self.address,
            av_transport: self.control.to_upnp(),
            rendering_control: self.rendering_control.as_ref().map(Service::to_upnp),
            connection_manager: self.connection_manager.as_ref().map(Service::to_upnp),
        })
    }

    fn state(&self) -> SinkState {
        self.status.state()
    }

    fn error_message(&self) -> Option<String> {
        self.status.message()
    }

    fn link(&self) -> Option<nd_core::sink::StreamLink> {
        self.status.link()
    }

    async fn start_stream(&self, source: CaptureSource) -> Result<()> {
        self.session
            .run(&self.status, |cancelled| {
                Box::pin(session::run(
                    self.address,
                    &self.control,
                    source,
                    &self.status,
                    cancelled,
                ))
            })
            .await
    }

    async fn stop_stream(&self) -> Result<()> {
        self.session.stop();
        Ok(())
    }
}
