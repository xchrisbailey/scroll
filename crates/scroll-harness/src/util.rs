use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::{HarnessError, HarnessResult};

const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// Current wall-clock time as milliseconds since the Unix epoch.
pub(crate) fn now_epoch_ms() -> Option<u64> {
    let dur = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(dur.as_millis()).ok()
}

/// Condenses multi-line text into a compact single-line title capped at `max_chars` characters.
pub(crate) fn compact_title(text: &str, max_chars: usize) -> String {
    let single_line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .trim();
    if max_chars == 0 || single_line.chars().count() <= max_chars {
        single_line.to_string()
    } else {
        let truncated: String = single_line.chars().take(max_chars - 1).collect();
        format!("{truncated}…")
    }
}

/// Parses an `http://` endpoint into `(host, port, base_path)`.
pub(crate) fn parse_http_endpoint(endpoint: &str) -> HarnessResult<(String, u16, String)> {
    let trimmed = endpoint.trim().trim_end_matches('/');
    let rest = trimmed.strip_prefix("http://").ok_or_else(|| {
        HarnessError::Protocol(format!(
            "unsupported HTTP endpoint '{endpoint}': expected http://..."
        ))
    })?;
    let (authority, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/').to_string()),
        None => (rest, String::new()),
    };
    let (host, port) = if let Some(colon) = authority.rfind(':') {
        let host = &authority[..colon];
        let port: u16 = authority[colon + 1..].parse().map_err(|_| {
            HarnessError::Protocol(format!("invalid port in HTTP endpoint '{endpoint}'"))
        })?;
        (host.to_string(), port)
    } else {
        (authority.to_string(), 80)
    };
    if host.is_empty() {
        return Err(HarnessError::Protocol(format!(
            "missing host in HTTP endpoint '{endpoint}'"
        )));
    }
    Ok((host, port, base_path))
}

/// Sends an HTTP/1.1 `GET` request to `endpoint + path` and parses the JSON response body.
pub(crate) fn http_get_json(endpoint: &str, path: &str) -> HarnessResult<Value> {
    http_json_request("GET", endpoint, path, None)
}

/// Sends an HTTP/1.1 `POST` request with a JSON body to `endpoint + path` and parses the JSON response.
pub(crate) fn http_post_json(endpoint: &str, path: &str, body: &Value) -> HarnessResult<Value> {
    let encoded = serde_json::to_string(body)
        .map_err(|err| HarnessError::Protocol(format!("serialize HTTP JSON body: {err}")))?;
    http_json_request("POST", endpoint, path, Some(&encoded))
}

fn http_json_request(
    method: &str,
    endpoint: &str,
    path: &str,
    body: Option<&str>,
) -> HarnessResult<Value> {
    let (host, port, base_path) = parse_http_endpoint(endpoint)?;
    let full_path = format!("{base_path}{path}");

    let mut stream = TcpStream::connect((host.as_str(), port))?;
    stream.set_read_timeout(Some(HTTP_TIMEOUT))?;
    stream.set_write_timeout(Some(HTTP_TIMEOUT))?;

    let request = match body {
        Some(payload) => format!(
            "{method} {full_path} HTTP/1.1\r\nHost: {host}:{port}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        ),
        None => format!(
            "{method} {full_path} HTTP/1.1\r\nHost: {host}:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
        ),
    };
    stream.write_all(request.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| {
            HarnessError::Protocol(format!(
                "invalid HTTP status line from {endpoint}: '{}'",
                status_line.trim()
            ))
        })?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut header_line = String::new();
        let read = reader.read_line(&mut header_line)?;
        if read == 0 || header_line.trim().is_empty() {
            break;
        }
        if let Some((name, val)) = header_line.split_once(':') {
            let name_lower = name.trim().to_ascii_lowercase();
            let val_trimmed = val.trim();
            if name_lower == "content-length" {
                content_length = val_trimmed.parse().ok();
            } else if name_lower == "transfer-encoding"
                && val_trimmed.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    let resp_body = if chunked {
        read_chunked_body(&mut reader)?
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf)?;
        buf
    } else {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf)?;
        buf
    };

    if !(200..300).contains(&status_code) {
        let body_text = String::from_utf8_lossy(&resp_body);
        return Err(HarnessError::Protocol(format!(
            "HTTP {method} {full_path} returned {status_code}: {}",
            body_text.trim()
        )));
    }

    serde_json::from_slice(&resp_body)
        .map_err(|err| HarnessError::Protocol(format!("invalid JSON from {full_path}: {err}")))
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> HarnessResult<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        if reader.read_line(&mut size_line)? == 0 {
            break;
        }
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(hex_part, 16)
            .map_err(|err| HarnessError::Protocol(format!("invalid HTTP chunk size: {err}")))?;
        if chunk_size == 0 {
            break;
        }
        let mut chunk = vec![0u8; chunk_size];
        reader.read_exact(&mut chunk)?;
        out.extend_from_slice(&chunk);
        let mut crlf = String::new();
        let _ = reader.read_line(&mut crlf);
    }
    Ok(out)
}
