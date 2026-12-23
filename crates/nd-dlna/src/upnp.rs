//! Talking to a UPnP device: fetching its description and invoking SOAP.
//!
//! ## Why a hand-written HTTP client
//!
//! The whole conversation with a renderer is six requests: one `GET` for the
//! device description, one for the service list, and four SOAP `POST`s of
//! roughly 600 bytes each. Bodies are small and framed by `Content-Length`. A
//! general HTTP client would be the largest dependency in the workspace for
//! that, and the crate already hand-writes the server side of HTTP for the
//! same reason.
//!
//! ## The XML is untrusted
//!
//! Everything parsed here arrives from a device on the LAN, and the friendly
//! name ends up in the interface. Sizes are capped before reading, the name
//! goes through [`nd_core::sink::sanitize_name`], and the extraction is a
//! plain tag scan with no entity or reference resolution.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use nd_core::{NdError, Result};

/// A device answers a description or a SOAP call in well under this.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// Descriptions run to a few kilobytes; SOAP replies to a few hundred bytes.
/// `GetProtocolInfo` is the outlier and still under 64 KiB on every set seen.
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

/// An absolute `http://host:port/path` split into the parts a request needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// Verbatim `host:port`, for the `Host` header.
    pub authority: String,
    pub addr: SocketAddr,
    pub path: String,
}

impl Endpoint {
    /// Parses an absolute URL. `https` is refused rather than silently
    /// downgraded: no renderer uses it, and quietly speaking plaintext to
    /// something that asked for TLS is the wrong way to find that out.
    pub fn parse(url: &str) -> Option<Self> {
        let rest = url.strip_prefix("http://")?;
        let (authority, path) = match rest.find('/') {
            Some(at) => (&rest[..at], &rest[at..]),
            None => (rest, "/"),
        };
        if !is_request_target(path) {
            return None;
        }
        // An SSDP `LOCATION` always carries a literal address, never a name to
        // resolve, so this parses rather than does DNS.
        let addr: SocketAddr = if authority.contains(':') {
            authority.parse().ok()?
        } else {
            format!("{authority}:80").parse().ok()?
        };
        Some(Self {
            authority: authority.to_string(),
            addr,
            path: path.to_string(),
        })
    }

    /// Resolves a `controlURL` from a description against this endpoint.
    ///
    /// The value may be absolute, root-relative, or relative; all three occur
    /// in the wild, and a Panasonic uses the root-relative form. An absolute
    /// one must stay on this device: the description is the device's own
    /// word, and following it to another address would let any host on the
    /// network aim our requests at a third machine or a loopback service.
    pub fn resolve(&self, target: &str) -> Option<Self> {
        if target.starts_with("http://") {
            return Self::parse(target).filter(|other| other.addr.ip() == self.addr.ip());
        }
        if !is_request_target(target) {
            return None;
        }
        let path = if let Some(absolute) = target.strip_prefix('/') {
            format!("/{absolute}")
        } else {
            let base = self.path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
            format!("{base}/{target}")
        };
        Some(Self {
            authority: self.authority.clone(),
            addr: self.addr,
            path,
        })
    }

    pub fn url(&self) -> String {
        format!("http://{}{}", self.authority, self.path)
    }
}

/// Whether `path` can go into a request line as it is.
///
/// It comes from a device: a space, CR or LF in it would end the request line
/// early and let the device write the rest of our request.
fn is_request_target(path: &str) -> bool {
    path.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Performs one request and returns the body.
///
/// `extra` holds any header lines beyond the standard block, each ending in
/// CRLF. An empty `body` makes this a `GET`.
async fn request(endpoint: &Endpoint, extra: &str, body: &str) -> Result<String> {
    let (method, framing) = if body.is_empty() {
        ("GET", String::new())
    } else {
        ("POST", format!("Content-Length: {}\r\n", body.len()))
    };
    let head = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: {authority}\r\n\
         User-Agent: Linux/1.0 UPnP/1.0 BigNetScreen/1.0\r\n\
         Connection: close\r\n\
         {framing}{extra}\r\n",
        path = endpoint.path,
        authority = endpoint.authority,
    );

    let exchange = async {
        let mut stream = TcpStream::connect(endpoint.addr)
            .await
            .map_err(NdError::network)?;
        stream
            .write_all(head.as_bytes())
            .await
            .map_err(NdError::network)?;
        stream
            .write_all(body.as_bytes())
            .await
            .map_err(NdError::network)?;
        read_response(&mut stream).await
    };

    let raw = tokio::time::timeout(REQUEST_TIMEOUT, exchange)
        .await
        .map_err(|_| NdError::Network(format!("{} did not answer in time", endpoint.url())))??;

    let (head, body) = raw
        .split_once("\r\n\r\n")
        .ok_or_else(|| NdError::Protocol("the device sent no complete HTTP headers".into()))?;

    let status = head.split_whitespace().nth(1).unwrap_or("");
    if status != "200" {
        // A SOAP fault arrives as 500 with the reason in the body; the caller
        // gets the code, and the detail goes to the log where it belongs.
        tracing::debug!(%status, url = %endpoint.url(), body = %truncated(body), "the device refused");
        return Err(NdError::Protocol(format!(
            "the device answered {} to {}",
            if status.is_empty() { "nothing" } else { status },
            endpoint.path
        )));
    }
    Ok(body.to_string())
}

fn truncated(text: &str) -> String {
    text.chars().take(400).collect()
}

/// Reads one response, framed the way the device actually framed it.
///
/// `Content-Length` first, EOF only as the fallback. We ask for
/// `Connection: close`, and a Panasonic answers with a length and then holds
/// the connection open anyway: reading to EOF against it blocks for the whole
/// request timeout and every SOAP call fails. A response longer than
/// [`MAX_RESPONSE_BYTES`] is refused rather than cut short.
async fn read_response<R: AsyncRead + Unpin>(stream: &mut R) -> Result<String> {
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    // Headers first: the body cannot be framed before they are known.
    let head_end = loop {
        if let Some(at) = find_blank_line(&raw) {
            break at;
        }
        let read = stream.read(&mut chunk).await.map_err(NdError::network)?;
        if read == 0 {
            return Err(NdError::Protocol(
                "the device closed the connection mid-header".into(),
            ));
        }
        raw.extend_from_slice(&chunk[..read]);
        if raw.len() > MAX_RESPONSE_BYTES {
            return Err(NdError::Protocol(
                "the device sent oversized headers".into(),
            ));
        }
    };

    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
    let want = content_length(&head);
    let body_start = head_end + 4;
    let oversized = || NdError::Protocol("the device sent an oversized response".into());
    if want.is_some_and(|length| length > MAX_RESPONSE_BYTES.saturating_sub(body_start)) {
        return Err(oversized());
    }

    loop {
        if want.is_some_and(|length| raw.len() - body_start >= length) {
            break;
        }
        if raw.len() > MAX_RESPONSE_BYTES {
            return Err(oversized());
        }
        let read = stream.read(&mut chunk).await.map_err(NdError::network)?;
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..read]);
    }
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

fn find_blank_line(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

/// The declared body length, if the device declared one.
fn content_length(head: &str) -> Option<usize> {
    head.split("\r\n").find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse().ok())
            .flatten()
    })
}

/// Fetches a device description.
///
/// # Errors
///
/// [`NdError::Network`] when the device is not reached in time, and
/// [`NdError::Protocol`] when its answer is not a complete HTTP success.
pub async fn describe(location: &Endpoint) -> Result<String> {
    request(location, "", "").await
}

/// Invokes one SOAP action and returns the response body.
///
/// `arguments` is the already-built XML of the action's children: each caller
/// has a small fixed set, built and escaped by hand. The action is sent under
/// the service's announced type, in `SOAPACTION` and in the namespace alike.
pub(crate) async fn soap(service: &Service, action: &str, arguments: &str) -> Result<String> {
    let service_type = service.service_type();
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action} xmlns:u=\"{service_type}\">{arguments}</u:{action}></s:Body>\
         </s:Envelope>"
    );
    let extra = format!(
        "Content-Type: text/xml; charset=\"utf-8\"\r\n\
         SOAPAction: \"{service_type}#{action}\"\r\n"
    );
    request(&service.endpoint, &extra, &body).await
}

/// The text of the first `<tag>` in `xml`, trimmed.
///
/// Namespace prefixes are ignored on purpose: devices send `<friendlyName>`,
/// `<dlna:friendlyName>` and worse, and matching the suffix is what makes the
/// same scan work across them.
pub fn tag_text<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let mut cursor = 0usize;
    let mut body_start = None;
    while let Some(offset) = xml[cursor..].find('<') {
        let open = cursor + offset;
        let close = open + xml[open..].find('>')?;
        let inner = &xml[open + 1..close];
        let closing = inner.starts_with('/');
        // Stop at whatever ends the name: attributes, or a self-closing slash.
        let name = inner
            .trim_start_matches('/')
            .split([' ', '\t', '\r', '\n', '/'])
            .next()
            .unwrap_or("");
        // `<dlna:friendlyName>` is the same element as `<friendlyName>`, and
        // `<myFriendlyName>` is not: the whole part after the colon must match.
        if name.rsplit(':').next() == Some(tag) {
            match (closing, body_start) {
                (false, None) => body_start = Some(close + 1),
                (true, Some(start)) => return Some(xml[start..open].trim()),
                _ => {}
            }
        }
        cursor = close + 1;
    }
    None
}

/// The prefix of every service type the UPnP Forum standardised.
const STANDARD_SERVICE: &str = "urn:schemas-upnp-org:service:";

/// A standard service of a renderer: where its actions are posted, and the
/// service type the renderer announced for it, version included.
///
/// Actions go out under the announced type. The UPnP Device Architecture
/// (2.0, §3.1.1) lets a control point name any version the device supports,
/// at or above the one that defined the action, and requires `SOAPACTION` and
/// the action element's namespace to name the same one. A device announces
/// the highest version it supports (§2.3), and every action sent here dates
/// from version 1, so the announced type is always valid: a television
/// announcing `AVTransport:3`, as Philips models do, is addressed as version 3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Service {
    pub endpoint: Endpoint,
    /// Private, so that only a type that passed [`is_standard_service`] can
    /// reach a request header.
    service_type: String,
}

impl Service {
    /// The standard service `name`, such as `AVTransport`, in a description
    /// fetched from `location`, in whichever version the device announces.
    ///
    /// A renderer's description lists several services and only their order
    /// tells them apart, so this walks the `<service>` blocks: a search of the
    /// whole document can return RenderingControl's URL for an AVTransport
    /// request.
    pub fn find(description: &str, location: &Endpoint, name: &str) -> Option<Self> {
        for block in description.split("<service>").skip(1) {
            let block = block.split("</service>").next()?;
            let Some(service_type) = tag_text(block, "serviceType") else {
                continue;
            };
            if is_standard_service(service_type, name) {
                return Some(Self {
                    endpoint: location.resolve(tag_text(block, "controlURL")?)?,
                    service_type: service_type.to_string(),
                });
            }
        }
        None
    }

    /// A service handed over as plain strings, checked as strictly as one
    /// read from a description.
    pub fn from_parts(control_url: &str, service_type: &str, name: &str) -> Option<Self> {
        if !is_standard_service(service_type, name) {
            return None;
        }
        Some(Self {
            endpoint: Endpoint::parse(control_url)?,
            service_type: service_type.to_string(),
        })
    }

    /// The announced type, such as `urn:schemas-upnp-org:service:AVTransport:3`.
    pub fn service_type(&self) -> &str {
        &self.service_type
    }

    /// The same service as plain strings, for [`nd_core::sink::UpnpRenderer`].
    pub fn to_upnp(&self) -> nd_core::sink::UpnpService {
        nd_core::sink::UpnpService {
            control_url: self.endpoint.url(),
            service_type: self.service_type.clone(),
        }
    }
}

/// Whether `service_type` is `urn:schemas-upnp-org:service:<name>:<version>`,
/// the version a positive integer.
///
/// The type comes from the device and goes into a request header and an XML
/// attribute, so nothing but that exact shape passes: no character that could
/// end either early.
fn is_standard_service(service_type: &str, name: &str) -> bool {
    service_type
        .strip_prefix(STANDARD_SERVICE)
        .and_then(|rest| rest.strip_prefix(name))
        .and_then(|rest| rest.strip_prefix(':'))
        .is_some_and(|version| {
            version.bytes().all(|byte| byte.is_ascii_digit())
                && version.parse::<u32>().is_ok_and(|version| version >= 1)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reply_framed_by_content_length() {
        // We ask for `Connection: close`, and the Panasonic answers with a
        // length and holds the socket open anyway. The writer here is never
        // dropped, so the read only returns if the length was honoured.
        let (mut device, mut ours) = tokio::io::duplex(4096);
        let body = "<ok/>";
        tokio::io::AsyncWriteExt::write_all(
            &mut device,
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();

        let response = tokio::time::timeout(Duration::from_secs(2), read_response(&mut ours))
            .await
            .expect("must not wait for an EOF that never comes")
            .expect("a well-formed reply");
        assert!(response.ends_with(body), "{response}");
    }

    #[tokio::test]
    async fn reply_without_length_reads_to_eof() {
        let (device, mut ours) = tokio::io::duplex(4096);
        let mut device = device;
        tokio::io::AsyncWriteExt::write_all(&mut device, b"HTTP/1.1 200 OK\r\n\r\n<ok/>")
            .await
            .unwrap();
        drop(device);
        let response = read_response(&mut ours).await.unwrap();
        assert!(response.ends_with("<ok/>"), "{response}");
    }

    #[tokio::test]
    async fn reply_over_the_cap_refused() {
        let unframed = "HTTP/1.1 200 OK\r\n\r\n";
        // Six digits whatever the body length near the cap, so the head's size is fixed.
        let framed = |length: usize| format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n");
        let framed_head = framed(MAX_RESPONSE_BYTES).len();
        let with_body = |head: String, total: usize| {
            let body = "x".repeat(total - head.len());
            format!("{head}{body}")
        };
        for (total, accepted) in [(MAX_RESPONSE_BYTES, true), (MAX_RESPONSE_BYTES + 1, false)] {
            let rows = [
                ("by EOF", with_body(unframed.to_string(), total)),
                ("by length", with_body(framed(total - framed_head), total)),
            ];
            for (framing, reply) in rows {
                assert_eq!(reply.len(), total);
                let result = read_response(&mut reply.as_bytes()).await;
                assert_eq!(result.is_ok(), accepted, "{framing}, {total} bytes");
                if let Ok(response) = result {
                    assert_eq!(response.len(), total, "{framing}: nothing dropped");
                }
            }
        }
    }

    #[test]
    fn length_header_is_case_insensitive() {
        assert_eq!(
            content_length("HTTP/1.1 200 OK\r\ncontent-length: 42"),
            Some(42)
        );
        assert_eq!(
            content_length("HTTP/1.1 200 OK\r\nContent-Length:  7 "),
            Some(7)
        );
        assert_eq!(
            content_length("HTTP/1.1 200 OK\r\nContent-Length: wat"),
            None
        );
        assert_eq!(content_length("HTTP/1.1 200 OK"), None);
    }

    /// Trimmed from the real Panasonic 75GX880 at `/dmr/ddd.xml`.
    const PANASONIC: &str = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0"><device>
<friendlyName>75GX880_Series</friendlyName>
<manufacturer>Panasonic</manufacturer>
<serviceList>
<service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
<controlURL>/dmr/control_0</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType>
<controlURL>/dmr/control_1</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
<controlURL>/dmr/control_2</controlURL></service>
</serviceList></device></root>"#;

    /// The service found, as `(path, announced type)`.
    fn found(description: &str, name: &str) -> Option<(String, String)> {
        let location = Endpoint::parse("http://192.168.1.59:55000/dmr/ddd.xml").unwrap();
        Service::find(description, &location, name)
            .map(|service| (service.endpoint.path, service.service_type))
    }

    #[test]
    fn picks_the_right_service_url() {
        // Searching the whole document for `controlURL` returns
        // RenderingControl's, and every later Play lands on the volume service.
        assert_eq!(
            found(PANASONIC, "AVTransport"),
            Some((
                "/dmr/control_2".into(),
                "urn:schemas-upnp-org:service:AVTransport:1".into()
            ))
        );
        assert_eq!(
            found(PANASONIC, "RenderingControl").map(|(path, _)| path),
            Some("/dmr/control_0".into())
        );
        assert_eq!(found(PANASONIC, "ContentDirectory"), None);
    }

    /// Trimmed from a Philips 50PUG6513/78 at `/dmr.xml`, which announces
    /// version 3 of every service and relative control URLs.
    const PHILIPS: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<root xmlns="urn:schemas-upnp-org:device-1-0" xmlns:dlna="urn:schemas-dlna-org:device-1-0">
<device><dlna:X_DLNADOC>DMR-1.50</dlna:X_DLNADOC>
<deviceType>urn:schemas-upnp-org:device:MediaRenderer:3</deviceType>
<friendlyName>50PUG6513/78</friendlyName>
<serviceList>
<service><serviceType>urn:schemas-upnp-org:service:RenderingControl:3</serviceType>
<controlURL>control/RenderingControl</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:3</serviceType>
<controlURL>control/ConnectionManager</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:AVTransport:3</serviceType>
<controlURL>control/AVTransport</controlURL></service>
</serviceList></device></root>"#;

    #[test]
    fn later_service_versions_keep_their_version() {
        for name in ["AVTransport", "RenderingControl", "ConnectionManager"] {
            assert_eq!(
                found(PHILIPS, name),
                Some((
                    format!("/dmr/control/{name}"),
                    format!("urn:schemas-upnp-org:service:{name}:3")
                ))
            );
        }
    }

    #[test]
    fn only_standard_service_types_pass() {
        let passes = |service_type| is_standard_service(service_type, "AVTransport");
        assert!(passes("urn:schemas-upnp-org:service:AVTransport:1"));
        assert!(passes("urn:schemas-upnp-org:service:AVTransport:3"));
        for refused in [
            // Another service whose name merely starts or ends the same way.
            "urn:schemas-upnp-org:service:XAVTransport:1",
            "urn:schemas-upnp-org:service:AVTransportX:1",
            // A vendor's service is not the standard one the actions belong to.
            "urn:example-com:service:AVTransport:1",
            // No usable version.
            "urn:schemas-upnp-org:service:AVTransport",
            "urn:schemas-upnp-org:service:AVTransport:",
            "urn:schemas-upnp-org:service:AVTransport:0",
            "urn:schemas-upnp-org:service:AVTransport:+1",
            "urn:schemas-upnp-org:service:AVTransport:x",
            // The type ends up in a request header and an XML attribute.
            "urn:schemas-upnp-org:service:AVTransport:1\r\nX-Injected: 1",
            "urn:schemas-upnp-org:service:AVTransport:1\" a=\"b",
        ] {
            assert!(!passes(refused), "{refused:?}");
        }
    }

    #[test]
    fn handed_over_service_rechecked() {
        let url = "http://192.168.1.59:55000/avt";
        let service = Service::from_parts(
            url,
            "urn:schemas-upnp-org:service:AVTransport:2",
            "AVTransport",
        )
        .unwrap();
        assert_eq!(service.to_upnp().control_url, url);
        assert_eq!(
            service.service_type(),
            "urn:schemas-upnp-org:service:AVTransport:2"
        );
        assert!(Service::from_parts(url, "AVTransport\r\n", "AVTransport").is_none());
        assert!(
            Service::from_parts(
                url,
                "urn:schemas-upnp-org:service:RenderingControl:1",
                "AVTransport"
            )
            .is_none()
        );
    }

    #[tokio::test]
    async fn actions_carry_the_announced_version() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/control/AVTransport",
            listener.local_addr().unwrap()
        );
        let service_type = "urn:schemas-upnp-org:service:AVTransport:3";
        let service = Service::from_parts(&url, service_type, "AVTransport").unwrap();
        let device = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 4096];
            while !String::from_utf8_lossy(&request).contains("</s:Envelope>") {
                let read = tokio::io::AsyncReadExt::read(&mut socket, &mut chunk)
                    .await
                    .unwrap();
                assert!(read > 0, "request ended early");
                request.extend_from_slice(&chunk[..read]);
            }
            let body = "<ok/>";
            tokio::io::AsyncWriteExt::write_all(
                &mut socket,
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            String::from_utf8(request).unwrap()
        };
        let (request, response) =
            tokio::join!(device, soap(&service, "Play", "<InstanceID>0</InstanceID>"));
        assert_eq!(response.unwrap(), "<ok/>");
        // UDA 2.0 §3.1.1: the header and the namespace name the same version.
        assert!(
            request.contains(&format!("SOAPAction: \"{service_type}#Play\"\r\n")),
            "{request}"
        );
        assert!(
            request.contains(&format!("<u:Play xmlns:u=\"{service_type}\">")),
            "{request}"
        );
    }

    #[test]
    fn the_friendly_name_is_read_back() {
        assert_eq!(tag_text(PANASONIC, "friendlyName"), Some("75GX880_Series"));
    }

    #[test]
    fn tag_match_ignores_namespace_prefix() {
        assert_eq!(
            tag_text("<dlna:friendlyName>X</dlna:friendlyName>", "friendlyName"),
            Some("X")
        );
        // `<myControlURL>` must not answer a request for `<controlURL>`.
        assert_eq!(
            tag_text("<myfriendlyName>X</myfriendlyName>", "friendlyName"),
            None
        );
    }

    #[test]
    fn truncated_document_yields_nothing() {
        assert_eq!(
            tag_text("<friendlyName>no closing tag", "friendlyName"),
            None
        );
        assert_eq!(tag_text("", "friendlyName"), None);
        assert_eq!(found("<service><serviceType>x", "AVTransport"), None);
    }

    #[test]
    fn splits_urls_for_requests() {
        let e = Endpoint::parse("http://192.168.1.59:55000/dmr/ddd.xml").unwrap();
        assert_eq!(e.authority, "192.168.1.59:55000");
        assert_eq!(e.path, "/dmr/ddd.xml");
        assert_eq!(e.addr.port(), 55000);
        // No port means the HTTP default.
        assert_eq!(
            Endpoint::parse("http://10.0.0.1/x").unwrap().addr.port(),
            80
        );
        // Not silently downgraded.
        assert!(Endpoint::parse("https://10.0.0.1/x").is_none());
        assert!(Endpoint::parse("192.168.1.59:55000/x").is_none());
    }

    #[test]
    fn control_urls_resolve_all_forms() {
        let base = Endpoint::parse("http://192.168.1.59:55000/dmr/ddd.xml").unwrap();
        assert_eq!(
            base.resolve("/dmr/control_2").unwrap().path,
            "/dmr/control_2"
        );
        assert_eq!(base.resolve("control_2").unwrap().path, "/dmr/control_2");
        let absolute = base.resolve("http://192.168.1.59:80/ctl").unwrap();
        assert_eq!(absolute.authority, "192.168.1.59:80");
        assert_eq!(absolute.path, "/ctl");
    }

    #[test]
    fn a_description_cannot_aim_requests_elsewhere() {
        let base = Endpoint::parse("http://192.168.1.59:55000/dmr/ddd.xml").unwrap();
        // Another host, loopback included, is not this device's service.
        assert!(base.resolve("http://127.0.0.1:631/admin").is_none());
        assert!(base.resolve("http://192.168.1.1/ctl").is_none());
        // Whitespace would let the device finish our request line for us.
        for target in ["ctl HTTP/1.1\r\nX: y", "/ctl\nX: y", "/a b"] {
            assert!(base.resolve(target).is_none(), "{target:?}");
        }
        assert!(Endpoint::parse("http://10.0.0.1/a\nX: y").is_none());
    }
}
