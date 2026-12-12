use memchr::memmem;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_WS_PAYLOAD: usize = 1024 * 1024;

pub(crate) fn http_get_local(port: u16, path: &str) -> Option<Vec<u8>> {
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(2)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    write!(s, "GET {} HTTP/1.0\r\nHost: 127.0.0.1:{}\r\n\r\n", path, port).ok()?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).ok()?;
    let at = memmem::find(&buf, b"\r\n\r\n")?;
    Some(buf[at + 4..].to_vec())
}

pub(crate) fn ws_eval(ws_url: &str, expr: &str) -> Option<String> {
    let rest = ws_url.strip_prefix("ws://")?;
    let (hostport, path) = rest.split_at(rest.find('/')?);
    let mut s = TcpStream::connect(hostport).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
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
