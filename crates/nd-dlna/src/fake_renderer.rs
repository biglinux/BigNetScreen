//! The HTTP half of the renderers the tests of this crate stand in for.

use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// How long a connection may stay open before its request arrives.
const SILENT_CONNECTION: Duration = Duration::from_secs(2);

/// The next request a control point makes to `listener`: the connection it is
/// answered on, its request line and headers, and its body. A connection the
/// control point opened without asking anything is passed over.
pub(crate) async fn next_request(listener: &TcpListener) -> (BufReader<TcpStream>, String, String) {
    loop {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let asked = tokio::time::timeout(SILENT_CONNECTION, socket.fill_buf()).await;
        if asked.is_ok_and(|sent| sent.is_ok_and(|sent| !sent.is_empty())) {
            let (headers, body) = read_request(&mut socket).await;
            return (socket, headers, body);
        }
    }
}

/// One HTTP request: its request line and headers, and its body.
pub(crate) async fn read_request(socket: &mut BufReader<TcpStream>) -> (String, String) {
    let mut headers = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert!(socket.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse::<usize>().unwrap();
        }
        headers.push_str(&line);
    }
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();
    (headers, String::from_utf8(body).unwrap())
}

/// Answers a request with `status`, such as `200 OK`, and `body`.
pub(crate) async fn answer(socket: &mut BufReader<TcpStream>, status: &str, body: &str) {
    let length = body.len();
    let reply = format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\n\r\n{body}");
    socket.write_all(reply.as_bytes()).await.unwrap();
}
