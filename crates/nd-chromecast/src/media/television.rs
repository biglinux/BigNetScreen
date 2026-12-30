//! A DLNA television for the queue tests: it answers each SOAP action as the
//! test says, and keeps what it was asked.

use std::sync::{Arc, Mutex};

use tokio::io::AsyncWriteExt;

use nd_core::sink::{UpnpRenderer, UpnpService};

use super::recording_sink::read_request;

pub(super) enum Answer {
    /// Success, with this content in the envelope.
    Of(String),
    /// A SOAP fault.
    Refusal,
    /// The connection closes with no answer.
    Silence,
}

pub(super) struct Television {
    pub(super) renderer: UpnpRenderer,
    heard: Arc<Mutex<Vec<(String, String)>>>,
    server: tokio::task::JoinHandle<()>,
}

/// The action a request asks for, named the same way in its header and body,
/// under the version its service announced.
fn checked_action(head: &str, body: &str) -> String {
    let action = head
        .split_once('#')
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(action, _)| action.to_string())
        .unwrap();
    let path = head.split_whitespace().nth(1).unwrap();
    let service = format!("urn:schemas-upnp-org:service:{}", &path[1..]);
    assert!(
        head.contains(&format!("SOAPAction: \"{service}#{action}\"")),
        "{head}"
    );
    assert!(
        body.contains(&format!("<u:{action} xmlns:u=\"{service}\">")),
        "{body}"
    );
    action
}

impl Television {
    /// `answer` is given each action's name and request body.
    pub(super) async fn start(
        mut answer: impl FnMut(&str, &str) -> Answer + Send + 'static,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // A different version for each service: every action must go out under
        // the one its own service announced, in the header and the namespace.
        let service = |name: &str, version: u32| UpnpService {
            control_url: format!("http://{address}/{name}:{version}"),
            service_type: format!("urn:schemas-upnp-org:service:{name}:{version}"),
            description_url: None,
        };
        let renderer = UpnpRenderer {
            address: address.ip(),
            av_transport: service("AVTransport", 3),
            rendering_control: Some(service("RenderingControl", 2)),
            connection_manager: Some(service("ConnectionManager", 1)),
        };
        let heard = Arc::new(Mutex::new(Vec::new()));
        let log = heard.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (head, body) = read_request(&mut socket).await;
                let action = checked_action(&head, &body);
                let answer = answer(&action, &body);
                log.lock().unwrap().push((action, body));
                let (status, content) = match answer {
                    Answer::Of(content) => ("200 OK", content),
                    Answer::Refusal => ("500 Internal Server Error", String::new()),
                    Answer::Silence => continue,
                };
                let body = format!("<s:Envelope><s:Body>{content}</s:Body></s:Envelope>");
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        Self {
            renderer,
            heard,
            server,
        }
    }

    /// The names of the requests it got, in order.
    pub(super) fn actions(&self) -> Vec<String> {
        let heard = self.heard.lock().unwrap();
        heard.iter().map(|(name, _)| name.clone()).collect()
    }

    /// The bodies of the requests for `action`, in order.
    pub(super) fn asked(&self, action: &str) -> Vec<String> {
        let heard = self.heard.lock().unwrap();
        heard
            .iter()
            .filter(|(name, _)| name == action)
            .map(|(_, body)| body.clone())
            .collect()
    }
}

impl Drop for Television {
    fn drop(&mut self) {
        self.server.abort();
    }
}
