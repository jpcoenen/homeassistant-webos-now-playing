use memchr::memmem;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

fn tls_config() -> Arc<ClientConfig> {
    static CFG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = ClientConfig::builder_with_provider(Arc::new(rustls_rustcrypto::provider()))
            .with_safe_default_protocol_versions()
            .expect("TLS protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(cfg)
    })
    .clone()
}

fn parse_response(resp: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let at = memmem::find(resp, b"\r\n\r\n").ok_or("no HTTP header")?;
    let status = std::str::from_utf8(&resp[..at])
        .ok()
        .and_then(|h| h.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    Ok((status, resp[at + 4..].to_vec()))
}

/// Minimal HTTPS client (HTTP/1.0, so no chunked replies). Returns (status, body).
pub(crate) fn https(method: &str, url: &str, body: Option<&[u8]>) -> Result<(u16, Vec<u8>), String> {
    let rest = url.strip_prefix("https://").ok_or("only https:// URLs")?;
    let (hostport, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let path = if path.is_empty() { "/" } else { path };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|e| e.to_string())?),
        None => (hostport, 443),
    };
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {}: {}", host, e))?
        .next()
        .ok_or("no address")?;
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| e.to_string())?;
    tcp.set_read_timeout(Some(Duration::from_secs(5))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(5))).ok();
    let name = ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
    let conn = ClientConnection::new(tls_config(), name).map_err(|e| e.to_string())?;
    let mut s = StreamOwned::new(conn, tcp);
    let mut req = format!(
        "{} {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: webos-now-playing\r\nAccept: */*\r\n",
        method, path, hostport
    );
    if let Some(b) = body {
        req += &format!("Content-Type: application/json\r\nContent-Length: {}\r\n", b.len());
    }
    req += "Connection: close\r\n\r\n";
    s.write_all(req.as_bytes()).map_err(|e| format!("tls: {}", e))?;
    if let Some(b) = body {
        s.write_all(b).map_err(|e| e.to_string())?;
    }
    s.flush().ok();
    let mut resp = Vec::new();
    if let Err(e) = s.read_to_end(&mut resp) {
        // Servers often close without TLS close_notify; keep what arrived.
        if resp.is_empty() {
            return Err(format!("tls read: {}", e));
        }
    }
    parse_response(&resp)
}

pub(crate) fn get_json(url: &str) -> Option<Value> {
    match https("GET", url, None) {
        Ok((200, b)) => serde_json::from_slice(&b).ok(),
        _ => None,
    }
}

pub(crate) fn post_json(url: &str, body: &Value) -> Result<(), String> {
    match https("POST", url, Some(body.to_string().as_bytes()))? {
        (s, _) if (200..300).contains(&s) => Ok(()),
        (s, b) => Err(format!("HTTP {}: {}", s, String::from_utf8_lossy(&b[..b.len().min(200)]))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_response_extracts_status_and_body() {
        let (status, body) = parse_response(b"HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n\r\nhello").unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"hello");
    }

    #[test]
    fn parse_response_rejects_missing_headers() {
        assert!(parse_response(b"not-http").is_err());
    }

    #[test]
    fn https_rejects_non_https_scheme() {
        assert_eq!(https("GET", "http://example.com", None), Err("only https:// URLs".into()));
    }
}
