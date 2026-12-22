//! A fake usage service: one request per connection.

use std::sync::Arc;

use parking_lot::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[derive(Debug, Clone, Default)]
pub(crate) struct Seen {
    pub path: String,
    /// `name: value` lines, names lowercase.
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Seen {
    pub fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map_or("", |(_, v)| v)
    }
}

/// Answers every request with `answer`'s status and body; returns the base
/// URL and the requests seen.
pub(crate) async fn serve(
    answer: impl Fn(&Seen) -> (u16, &'static str) + Send + 'static,
) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let mut sock = BufReader::new(sock);
            let mut req = Seen::default();
            let mut line = String::new();
            sock.read_line(&mut line).await.unwrap();
            req.path = line.split(' ').nth(1).unwrap_or_default().to_owned();
            loop {
                line.clear();
                sock.read_line(&mut line).await.unwrap();
                let Some((k, v)) = line.split_once(':') else {
                    break;
                };
                req.headers
                    .push((k.to_ascii_lowercase(), v.trim().to_owned()));
            }
            let mut body = vec![0; req.header("content-length").parse().unwrap_or(0)];
            sock.read_exact(&mut body).await.unwrap();
            req.body = String::from_utf8(body).unwrap();
            let (status, body) = answer(&req);
            seen.lock().push(req);
            let resp = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });
    (base, log)
}
