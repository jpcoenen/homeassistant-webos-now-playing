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
    if (300..400).contains(&status) {
        let head = String::from_utf8_lossy(&resp[..at]);
        let location = head
            .lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("location"))
            .map(|(_, v)| v.trim().as_bytes().to_vec());
        return Ok((status, location.unwrap_or_default()));
    }
    Ok((status, resp[at + 4..].to_vec()))
}

/// Split a URL into (uses TLS, everything after the scheme).
fn split_scheme(url: &str) -> Result<(bool, &str), String> {
    if let Some(rest) = url.strip_prefix("https://") {
        Ok((true, rest))
    } else if let Some(rest) = url.strip_prefix("http://") {
        Ok((false, rest))
    } else {
        Err("only http:// and https:// URLs".into())
    }
}

/// Minimal HTTP(S) client (HTTP/1.0, so no chunked replies). Returns (status, body).
/// Plain HTTP is for Home Assistant's local address, which has no TLS by default.
pub(crate) fn request(method: &str, url: &str, body: Option<&[u8]>) -> Result<(u16, Vec<u8>), String> {
    let (tls, rest) = split_scheme(url)?;
    let (hostport, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let path = if path.is_empty() { "/" } else { path };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|e| e.to_string())?),
        None => (hostport, if tls { 443 } else { 80 }),
    };
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {}: {}", host, e))?
        .next()
        .ok_or("no address")?;
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| e.to_string())?;
    tcp.set_read_timeout(Some(Duration::from_secs(5))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(5))).ok();
    if !tls {
        return exchange(tcp, method, path, hostport, body);
    }
    let name = ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
    let conn = ClientConnection::new(tls_config(), name).map_err(|e| e.to_string())?;
    exchange(StreamOwned::new(conn, tcp), method, path, hostport, body)
}

/// Send one request over an open connection and read the whole reply.
fn exchange<S: Read + Write>(
    mut s: S,
    method: &str,
    path: &str,
    hostport: &str,
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>), String> {
    let mut req = format!(
        "{} {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: webos-now-playing\r\nAccept: */*\r\n",
        method, path, hostport
    );
    if let Some(b) = body {
        req += &format!("Content-Type: application/json\r\nContent-Length: {}\r\n", b.len());
    }
    req += "Connection: close\r\n\r\n";
    s.write_all(req.as_bytes()).map_err(|e| format!("write: {}", e))?;
    if let Some(b) = body {
        s.write_all(b).map_err(|e| e.to_string())?;
    }
    s.flush().ok();
    let mut resp = Vec::new();
    if let Err(e) = s.read_to_end(&mut resp) {
        // Servers often close without TLS close_notify; keep what arrived.
        if resp.is_empty() {
            return Err(format!("read: {}", e));
        }
    }
    parse_response(&resp)
}

/// GET a JSON document, following a few redirects to other https:// addresses.
pub(crate) fn get_json(url: &str) -> Option<Value> {
    let mut url = url.to_string();
    for _ in 0..4 {
        match request("GET", &url, None) {
            Ok((200, b)) => return serde_json::from_slice(&b).ok(),
            Ok((301 | 302 | 303 | 307 | 308, b)) => url = redirect_target(&b)?,
            _ => return None,
        }
    }
    None
}

/// For a redirect, [`parse_response`] returns its Location as the body.
fn redirect_target(location: &[u8]) -> Option<String> {
    std::str::from_utf8(location).ok().filter(|u| u.starts_with("https://")).map(String::from)
}

pub(crate) fn post_json(url: &str, body: &Value) -> Result<(), String> {
    match request("POST", url, Some(body.to_string().as_bytes()))? {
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
    fn redirects_only_go_to_https() {
        let to = |l: &str| {
            let r = format!("HTTP/1.1 307 Temporary Redirect\r\nlocation: {}\r\n\r\nmoved", l);
            redirect_target(&parse_response(r.as_bytes()).unwrap().1)
        };
        assert_eq!(to("https://example.com/a?b=1").as_deref(), Some("https://example.com/a?b=1"));
        assert_eq!(to("http://example.com/a"), None);
        assert_eq!(to("/relative"), None);
    }

    #[test]
    fn parse_response_rejects_missing_headers() {
        assert!(parse_response(b"not-http").is_err());
    }

    #[test]
    fn request_rejects_unknown_scheme() {
        assert!(request("GET", "ftp://example.com", None).is_err());
    }

    #[test]
    fn post_json_works_over_plain_http() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/webhook/test", server.local_addr().unwrap());
        let t = std::thread::spawn(move || {
            let (mut c, _) = server.accept().unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 1024];
            while !got.ends_with(b"{\"state\":\"playing\"}") {
                let n = c.read(&mut buf).unwrap();
                assert!(n > 0);
                got.extend_from_slice(&buf[..n]);
            }
            c.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();
            String::from_utf8(got).unwrap()
        });
        assert_eq!(post_json(&url, &serde_json::json!({"state": "playing"})), Ok(()));
        assert!(t.join().unwrap().starts_with("POST /api/webhook/test HTTP/1.0\r\n"));
    }
}
