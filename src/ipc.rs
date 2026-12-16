use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::error::{Error, Result};

const CONNECT_READ_TIMEOUT: Duration = Duration::from_secs(180);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;

extern "C" {
    fn geteuid() -> u32;
}

fn current_euid() -> u32 {
    unsafe { geteuid() }
}

fn verify_private_socket(socket_path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(socket_path) else {
        return false;
    };
    metadata.file_type().is_socket()
        && metadata.uid() == current_euid()
        && (metadata.mode() & 0o077) == 0
}

pub fn encode_query_component(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn request_json(
    socket_path: &Path,
    method: &str,
    target: &str,
    body: Option<&Value>,
) -> Result<Option<Value>> {
    if !verify_private_socket(socket_path) {
        return Ok(None);
    }
    let mut stream = match UnixStream::connect(socket_path) {
        Ok(stream) => stream,
        Err(_) => return Ok(None),
    };
    stream.set_read_timeout(Some(CONNECT_READ_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let payload = match body {
        Some(value) => serde_json::to_vec(value)?,
        None => Vec::new(),
    };
    let head = if body.is_some() {
        format!(
            "{method} {target} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )
    } else {
        format!("{method} {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
    };
    let sent = stream.write_all(head.as_bytes()).is_ok() && (payload.is_empty() || stream.write_all(&payload).is_ok());
    let mut raw = Vec::new();
    let read = stream.take(MAX_RESPONSE_BYTES).read_to_end(&mut raw);
    if !sent && raw.is_empty() {
        return Ok(None);
    }
    settle_read(read, &raw)?;
    parse_response(&raw).map(Some)
}

fn settle_read(read: std::io::Result<usize>, raw: &[u8]) -> Result<()> {
    match read {
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset && reply_is_complete(raw) => Ok(()),
        other => other.map(|_| ()).map_err(Error::from),
    }
}

fn reply_is_complete(raw: &[u8]) -> bool {
    let Some(separator) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&raw[..separator]);
    let declared_length = head.lines().skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            value.trim().parse::<usize>().ok()
        } else {
            None
        }
    });
    declared_length == Some(raw.len() - separator - 4)
}

pub fn get_json(socket_path: &Path, target: &str) -> Result<Option<Value>> {
    request_json(socket_path, "GET", target, None)
}

pub fn post_json(socket_path: &Path, target: &str, body: &Value) -> Result<Option<Value>> {
    request_json(socket_path, "POST", target, Some(body))
}

fn parse_response(raw: &[u8]) -> Result<Value> {
    let separator = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| Error::runtime("daemon socket returned a truncated response"))?;
    let head = String::from_utf8_lossy(&raw[..separator]);
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| Error::runtime("daemon socket returned a malformed status line"))?;
    let body: Value = serde_json::from_slice(&raw[separator + 4..])
        .map_err(|_| Error::runtime("daemon socket returned a non-JSON body"))?;
    if status == 200 {
        return Ok(body);
    }
    let message = body
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("daemon request failed");
    Err(Error::runtime(format!("daemon: {message} (HTTP {status})")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset() -> std::io::Result<usize> {
        Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset))
    }

    #[test]
    fn a_reset_after_the_whole_declared_body_is_ignored() {
        let raw = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 13\r\n\r\n{\"error\":\"x\"}";
        assert!(settle_read(reset(), &raw[..raw.len() - 1]).is_err());
        assert!(settle_read(reset(), raw).is_ok());
    }

    #[test]
    fn a_reset_after_a_partial_body_is_an_error() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{\"pools\":";
        let error = settle_read(reset(), raw).unwrap_err();
        assert!(error.describe().to_lowercase().contains("reset"), "{}", error.describe());
    }

    #[test]
    fn a_reset_without_content_length_or_headers_is_an_error() {
        assert!(settle_read(reset(), b"HTTP/1.1 200 OK\r\n\r\n{}").is_err());
        assert!(settle_read(reset(), b"HTTP/1.1 200 OK\r\nContent-Le").is_err());
        assert!(settle_read(reset(), b"").is_err());
    }

    #[test]
    fn content_length_matches_case_insensitively() {
        let raw = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}";
        assert!(settle_read(reset(), raw).is_ok());
    }

    #[test]
    fn other_read_errors_are_not_ignored_and_clean_reads_pass() {
        let timed_out = Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
        assert!(settle_read(timed_out, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").is_err());
        assert!(settle_read(Ok(0), b"").is_ok());
    }
}
