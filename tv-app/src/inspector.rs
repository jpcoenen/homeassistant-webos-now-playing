use memchr::memmem;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_WS_PAYLOAD: usize = 1024 * 1024;
const MAX_HTTP_RESPONSE: usize = 1024 * 1024;

pub(crate) fn http_get_local(port: u16, path: &str) -> Option<Vec<u8>> {
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(2)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    write!(s, "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", path, port).ok()?;
    read_http_response(&mut s)
}

fn read_http_response<R: Read>(r: &mut R) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let body_start = loop {
        let n = r.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        if buf.len().saturating_add(n) > MAX_HTTP_RESPONSE {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(at) = memmem::find(&buf, b"\r\n\r\n") {
            break at + 4;
        }
    };

    let headers = std::str::from_utf8(&buf[..body_start - 4]).ok()?;
    let content_len = headers.lines().skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim().eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
    });

    if let Some(len) = content_len {
        let total = body_start.checked_add(len)?;
        if total > MAX_HTTP_RESPONSE {
            return None;
        }
        while buf.len() < total {
            let need = (total - buf.len()).min(chunk.len());
            let n = r.read(&mut chunk[..need]).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        return Some(buf[body_start..total].to_vec());
    }

    loop {
        let n = r.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        if buf.len().saturating_add(n) > MAX_HTTP_RESPONSE {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Some(buf[body_start..].to_vec())
}

pub(crate) fn ws_eval(ws_url: &str, expr: &str) -> Option<String> {
    let rest = ws_url.strip_prefix("ws://")?;
    let (hostport, path) = rest.split_at(rest.find('/')?);
    let mut s = TcpStream::connect(hostport).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        s,
        "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        path, hostport
    )
    .ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let hdr_end = loop {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = memmem::find(&buf, b"\r\n\r\n") {
            break i + 4;
        }
    };
    if !buf.starts_with(b"HTTP/1.1 101") {
        return None;
    }
    buf.drain(..hdr_end);

    // One masked text frame with the evaluate request.
    let msg = json!({"id": 1, "method": "Runtime.evaluate",
                     "params": {"expression": expr, "returnByValue": true}})
    .to_string();
    let n = msg.len();
    let mut frame = vec![0x81u8];
    if n < 126 {
        frame.push(0x80 | n as u8);
    } else if n < 65536 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(n as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(n as u64).to_be_bytes());
    }
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(7);
    let mask = nanos.to_be_bytes();
    frame.extend_from_slice(&mask);
    frame.extend(msg.bytes().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    s.write_all(&frame).ok()?;

    let mut need = |k: usize, buf: &mut Vec<u8>| -> Option<Vec<u8>> {
        while buf.len() < k {
            let n = s.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Some(buf.drain(..k).collect())
    };
    let mut payload = Vec::new();
    loop {
        let h = need(2, &mut buf)?;
        let mut len = (h[1] & 0x7f) as usize;
        if len == 126 {
            let b = need(2, &mut buf)?;
            len = u16::from_be_bytes([b[0], b[1]]) as usize;
        } else if len == 127 {
            let b = need(8, &mut buf)?;
            len = usize::try_from(u64::from_be_bytes(b.try_into().ok()?)).ok()?;
        }
        if payload.len().saturating_add(len) > MAX_WS_PAYLOAD {
            return None;
        }
        payload.extend(need(len, &mut buf)?);
        if h[0] & 0x80 != 0 {
            let v: Value = serde_json::from_slice(&payload).unwrap_or(Value::Null);
            payload.clear();
            if v["id"] == 1 {
                return v["result"]["result"]["value"].as_str().map(String::from);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor};

    struct KeepAliveReader {
        data: Vec<u8>,
        pos: usize,
    }

    impl Read for KeepAliveReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pos >= self.data.len() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "peer kept connection open"));
            }
            let n = (self.data.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn http_response_stops_at_content_length_without_eof() {
        // Matches Chromium DevTools inspector: no space after colon and keep-alive socket.
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length:13\r\nContent-Type:application/json\r\n\r\n[{\"id\":\"ok\"}]";
        let mut reader = KeepAliveReader { data: raw.to_vec(), pos: 0 };
        assert_eq!(read_http_response(&mut reader).as_deref(), Some(&b"[{\"id\":\"ok\"}]"[..]));
    }

    #[test]
    fn http_response_falls_back_to_eof_without_content_length() {
        let mut reader = Cursor::new(b"HTTP/1.0 200 OK\r\n\r\nhello");
        assert_eq!(read_http_response(&mut reader).as_deref(), Some(&b"hello"[..]));
    }

    #[test]
    fn http_response_rejects_oversized_content_length() {
        let raw = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", MAX_HTTP_RESPONSE + 1);
        let mut reader = Cursor::new(raw.into_bytes());
        assert_eq!(read_http_response(&mut reader), None);
    }
}
