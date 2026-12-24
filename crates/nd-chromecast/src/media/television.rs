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

impl Television {
    /// `answer` is given each action's name and request body.
    pub(super) async fn start(
        mut answer: impl FnMut(&str, &str) -> Answer + Send + 'static,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let service = |name: &str| UpnpService {
            control_url: format!("http://{address}/{name}"),
            service_type: format!("urn:schemas-upnp-org:service:{name}:1"),
            description_url: None,
        };
        let renderer = UpnpRenderer {
            address: address.ip(),
            av_transport: service("AVTransport"),
            rendering_control: Some(service("RenderingControl")),
            connection_manager: Some(service("ConnectionManager")),
        };
        let heard = Arc::new(Mutex::new(Vec::new()));
        let log = heard.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (head, body) = read_request(&mut socket).await;
                let action = head
                    .split_once('#')
                    .and_then(|(_, rest)| rest.split_once('"'))
                    .map(|(action, _)| action.to_string())
                    .unwrap();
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
