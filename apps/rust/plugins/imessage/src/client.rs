//! The plugin's restricted client: plain HTTP/1.1 to the server's loopback address with the token the server
//! issued at launch. It reaches only the channel routes, uploads and the chats its handles link to.

use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The most a response may hold: an attachment the server sends back is capped at upload.
const LIMIT: usize = 110 << 20;

#[derive(Clone)]
pub struct Client {
    pub address: String,
    pub token: String,
}

pub struct Answer {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Answer {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

impl Client {
    pub async fn post(&self, path: &str, body: &serde_json::Value) -> Result<Answer, String> {
        self.send("POST", path, &serde_json::to_vec(body).unwrap(), "application/json").await
    }

    pub async fn get(&self, path: &str) -> Result<Answer, String> {
        self.send("GET", path, &[], "application/json").await
    }

    /// Uploads a file as the app does, as multipart form data.
    pub async fn upload(&self, file: &Path, name: &str, mime: &str) -> Result<Answer, String> {
        let data = std::fs::read(file).map_err(|error| error.to_string())?;
        let boundary = format!("polymux{}", polymux_plugin_kit::random_text());
        let safe: String = name.chars().filter(|c| !matches!(c, '"' | '\r' | '\n' | '\\')).collect();
        let mut body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{safe}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(&data);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        self.send("POST", "/attachments", &body, &format!("multipart/form-data; boundary={boundary}")).await
    }

    async fn send(&self, method: &str, path: &str, body: &[u8], kind: &str) -> Result<Answer, String> {
        let mut stream = TcpStream::connect(&self.address).await.map_err(|error| error.to_string())?;
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.address,
            self.token,
            body.len()
        );
        stream.write_all(head.as_bytes()).await.map_err(|error| error.to_string())?;
        stream.write_all(body).await.map_err(|error| error.to_string())?;
        let mut raw = Vec::new();
        (&mut stream).take(LIMIT as u64 + 65536).read_to_end(&mut raw).await.map_err(|error| error.to_string())?;
        parse(&raw)
    }
}

/// Reads a response: its status, and a body sized by `Content-Length`, chunked, or running to the end.
pub fn parse(raw: &[u8]) -> Result<Answer, String> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("incomplete response")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or("bad status line")?;
    let mut length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            length = value.parse::<usize>().ok();
        } else if name.eq_ignore_ascii_case("transfer-encoding") && value.eq_ignore_ascii_case("chunked") {
            chunked = true;
        }
    }
    let rest = &raw[split + 4..];
    let body = if chunked {
        let mut body = Vec::new();
        let mut at = 0;
        loop {
            let end = rest[at..].windows(2).position(|w| w == b"\r\n").ok_or("bad chunk")? + at;
            let size = usize::from_str_radix(String::from_utf8_lossy(&rest[at..end]).split(';').next().unwrap_or("").trim(), 16)
                .map_err(|_| "bad chunk size")?;
            if size == 0 {
                break;
            }
            let start = end + 2;
            body.extend_from_slice(rest.get(start..start + size).ok_or("short chunk")?);
            at = start + size + 2;
        }
        body
    } else if let Some(length) = length {
        rest.get(..length).ok_or("short body")?.to_vec()
    } else {
        rest.to_vec()
    };
    Ok(Answer { status, body })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_are_read_by_length_or_in_chunks() {
        let plain = parse(b"HTTP/1.1 202 Accepted\r\nContent-Length: 7\r\n\r\n{\"a\":1}").unwrap();
        assert_eq!((plain.status, plain.json()["a"].as_i64()), (202, Some(1)));
        let chunked = parse(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n").unwrap();
        assert_eq!(chunked.body, b"abcde");
        assert!(parse(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort").is_err());
    }
}
