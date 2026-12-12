//! tv-now-playing: report what is playing on this (rooted) LG webOS TV to Home Assistant.
//!
//! Runs on the TV as one static binary. Everything is read locally and read-only:
//!   - foreground app ............ luna applicationManager (via `luna-send`)
//!   - playing / paused .......... luna ACB service (any app, incl. Netflix)
//!   - OPeN (dev.homebrew.npotv) . its player overlay, via the local web inspector (127.0.0.1:9998)
//!   - YouTube (Cobalt) .......... current page address in the app's native heap -> video id
//!   - Plex (web app) ............ newest timeline report in the renderer's native heap,
//!                                 title looked up once per item in the JavaScript heap
//! No account tokens are read, stored or sent: only whitelisted fields are extracted from memory.
//! Changes are POSTed as JSON to a Home Assistant webhook (config.json) over built-in TLS 1.3.

use memchr::memmem;
use regex::bytes::Regex as BRegex;
use regex::Regex;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const APP_OPEN: &str = "dev.homebrew.npotv";
const APP_YT: &str = "youtube.leanback.v4";
const APP_PLEX: &str = "cdp-30";
const PLEX_STALE: Duration = Duration::from_secs(30);

// ------------------------------------------------------------------ config & logging

struct Config {
    webhook_url: String,
    interval: f64,
    heartbeat: f64,
    debug: bool,
    acb_uri: String,
}

/// `--config PATH`, else config.json next to the binary. The app keeps it outside its own
/// folder (/home/root/tv-now-playing) so app updates don't wipe the connection.
fn load_config(arg: Option<PathBuf>) -> Config {
    let path = arg.unwrap_or_else(|| {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
        exe.parent().map(|p| p.join("config.json")).unwrap_or_else(|| "config.json".into())
    });
    let v: Value = serde_json::from_slice(&fs::read(&path).unwrap_or_else(|e| {
        eprintln!("cannot read {}: {}", path.display(), e);
        std::process::exit(2)
    }))
    .expect("config.json is not valid JSON");
    Config {
        webhook_url: v["webhook_url"].as_str().expect("webhook_url missing").to_string(),
        interval: v["interval"].as_f64().unwrap_or(2.0),
        heartbeat: v["heartbeat"].as_f64().unwrap_or(30.0),
        debug: v["debug"].as_bool().unwrap_or(false),
        acb_uri: v["acb_uri"]
            .as_str()
            .unwrap_or("luna://com.webos.service.acb/getForegroundAppInfo")
            .to_string(),
    }
}

fn log(msg: &str) {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    println!("{} {}", t, msg);
}

// ------------------------------------------------------------------ small helpers

fn luna(uri: &str, payload: &str) -> Value {
    Command::new("luna-send")
        .args(["-n", "1", "-w", "3000", uri, payload])
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|o| serde_json::from_slice(&o.stdout).ok())
        .unwrap_or(Value::Null)
}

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

/// Minimal HTTPS client (HTTP/1.0, so no chunked replies). Returns (status, body).
fn https(method: &str, url: &str, body: Option<&[u8]>) -> Result<(u16, Vec<u8>), String> {
    let rest = url.strip_prefix("https://").ok_or("only https:// URLs")?;
    let (hostport, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let path = if path.is_empty() { "/" } else { path };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|e| e.to_string())?),
        None => (hostport, 443),
    };
    let addr = (host, port).to_socket_addrs().map_err(|e| format!("resolve {}: {}", host, e))?
        .next().ok_or("no address")?;
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| e.to_string())?;
    tcp.set_read_timeout(Some(Duration::from_secs(5))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(5))).ok();
    let name = ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
    let conn = ClientConnection::new(tls_config(), name).map_err(|e| e.to_string())?;
    let mut s = StreamOwned::new(conn, tcp);
    let mut req = format!("{} {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: tv-now-playing\r\nAccept: */*\r\n",
                          method, path, hostport);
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
    let at = memmem::find(&resp, b"\r\n\r\n").ok_or("no HTTP header")?;
    let status = std::str::from_utf8(&resp[..at]).ok()
        .and_then(|h| h.split_whitespace().nth(1)).and_then(|c| c.parse().ok()).unwrap_or(0);
    Ok((status, resp[at + 4..].to_vec()))
}

fn get_json(url: &str) -> Option<Value> {
    match https("GET", url, None) {
        Ok((200, b)) => serde_json::from_slice(&b).ok(),
        _ => None,
    }
}

fn post_json(url: &str, body: &Value) -> Result<(), String> {
    match https("POST", url, Some(body.to_string().as_bytes()))? {
        (s, _) if (200..300).contains(&s) => Ok(()),
        (s, b) => Err(format!("HTTP {}: {}", s, String::from_utf8_lossy(&b[..b.len().min(200)]))),
    }
}

struct Region {
    start: u64,
    end: u64,
    perms: String,
    name: String,
}

fn maps(pid: u32) -> Vec<Region> {
    let s = fs::read_to_string(format!("/proc/{}/maps", pid)).unwrap_or_default();
    s.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let (range, perms) = (it.next()?, it.next()?);
            let name = it.nth(3).unwrap_or("").to_string();
            let (a, b) = range.split_once('-')?;
            Some(Region {
                start: u64::from_str_radix(a, 16).ok()?,
                end: u64::from_str_radix(b, 16).ok()?,
                perms: perms.to_string(),
                name,
            })
        })
        .collect()
}

/// Read-only copy of part of another process's memory.
fn read_mem(f: &File, start: u64, end: u64) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; (end - start) as usize];
    f.read_exact_at(&mut buf, start).ok()?;
    Some(buf)
}

fn read_named(pid: u32, name: &str) -> Option<Vec<u8>> {
    let r = maps(pid).into_iter().find(|r| r.name == name && r.perms.starts_with('r'))?;
    let f = File::open(format!("/proc/{}/mem", pid)).ok()?;
    read_mem(&f, r.start, r.end)
}

fn pids() -> impl Iterator<Item = u32> {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
}

fn cmdline(pid: u32) -> String {
    fs::read(format!("/proc/{}/cmdline", pid))
        .map(|b| String::from_utf8_lossy(&b).replace('\0', " "))
        .unwrap_or_default()
}

fn alive(pid: u32) -> bool {
    fs::metadata(format!("/proc/{}", pid)).is_ok()
}

/// JSON string contents as found in memory (with escapes) -> String.
fn json_text(raw: &[u8]) -> String {
    let mut q = Vec::with_capacity(raw.len() + 2);
    q.push(b'"');
    q.extend_from_slice(raw);
    q.push(b'"');
    serde_json::from_slice::<String>(&q).unwrap_or_else(|_| String::from_utf8_lossy(raw).into_owned())
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ------------------------------------------------------------------ OPeN (local inspector)

const OPEN_EXPR: &str = r#"(function(){var q=function(s){var e=document.querySelector(s);return e?e.textContent:null;};
var v=document.querySelector('video');var live=document.querySelector('.p-live');
return JSON.stringify({title:q('.p-title'),sub:q('.p-sub'),live:!!(live&&live.offsetParent),
video:v&&v.currentSrc?{paused:v.paused,ended:v.ended,t:v.currentTime,d:v.duration}:null});})()"#;

fn http_get_local(port: u16, path: &str) -> Option<Vec<u8>> {
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(2)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    write!(s, "GET {} HTTP/1.0\r\nHost: 127.0.0.1:{}\r\n\r\n", path, port).ok()?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).ok()?;
    let at = memmem::find(&buf, b"\r\n\r\n")?;
    Some(buf[at + 4..].to_vec())
}

fn ws_eval(ws_url: &str, expr: &str) -> Option<String> {
    let rest = ws_url.strip_prefix("ws://")?;
    let (hostport, path) = rest.split_at(rest.find('/')?);
    let mut s = TcpStream::connect(hostport).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    write!(s, "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
               Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
           path, hostport).ok()?;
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
                     "params": {"expression": expr, "returnByValue": true}}).to_string();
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
            len = u64::from_be_bytes(b.try_into().ok()?) as usize;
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

fn read_open() -> Option<Map<String, Value>> {
    let pages: Value = serde_json::from_slice(&http_get_local(9998, "/json")?).ok()?;
    let page = pages.as_array()?.iter().find(|p| p["url"].as_str().unwrap_or("").contains(APP_OPEN))?;
    let r: Value = serde_json::from_str(&ws_eval(page["webSocketDebuggerUrl"].as_str()?, OPEN_EXPR)?).ok()?;
    let mut out = Map::new();
    let v = &r["video"];
    if v.is_null() || v["ended"] == true {
        out.insert("state".into(), "idle".into());
        return Some(out);
    }
    out.insert("state".into(), if v["paused"] == true { "paused" } else { "playing" }.into());
    out.insert("title".into(), r["title"].clone());
    out.insert("subtitle".into(), r["sub"].clone());
    out.insert("live".into(), r["live"].clone());
    if r["live"] != true {
        out.insert("position".into(), json!(v["t"].as_f64().unwrap_or(0.0) as i64));
        if let Some(d) = v["d"].as_f64().filter(|d| d.is_finite() && *d < 1e7) {
            out.insert("duration".into(), json!(d as i64));
        }
    }
    let re = Regex::new(r"S(\d+)\D+Afl\. (\d+)").unwrap();
    if let Some(c) = r["sub"].as_str().and_then(|s| re.captures(s)) {
        out.insert("season".into(), json!(c[1].parse::<i64>().unwrap_or(0)));
        out.insert("episode".into(), json!(c[2].parse::<i64>().unwrap_or(0)));
    }
    Some(out)
}

// ------------------------------------------------------------------ YouTube (Cobalt native heap)

/// Media time of the newest decoded video frame, from LG's video decoder driver. The timestamps are
/// the stream's own (MSE) media times, so this is the real position, also after seeks. Read-only.
fn decoder_time() -> Option<f64> {
    // The proc file streams: a read starts with the tail of the previous record, then
    // "#ENDOFREAD_n" and a fresh record. The last timestamp line is the current one.
    let s = fs::read_to_string("/proc/lxvdec/last_created/status").ok()?;
    let ns: u64 = s.lines().rev().find_map(|l| l.strip_prefix("current_decoded.timestamp="))?.trim().parse().ok()?;
    let secs = ns as f64 / 1e9;
    (secs > 0.0 && secs < 1e6).then_some(secs)
}

struct YouTube {
    re: BRegex,
    stats: BRegex,
    cache: HashMap<String, (Option<String>, Option<String>)>,
    /// Fallback position: YouTube's own playback reports (api/stats/watchtime|playback|qoe) carry
    /// the media time (`cmt`) and length (`len`) every 10-40 s; in between we count forward while
    /// the TV reports playing. Used only when the decoder gives no timestamp.
    pos: Option<PosTrack>,
    /// Video length per id from YouTube's player API (when the playback reports don't have it).
    lengths: HashMap<String, (Option<f64>, Instant)>,
    /// Last video id seen, to ride out a cycle where the page address is being rewritten.
    last_vid: Option<(String, Instant)>,
}

struct PosTrack {
    vid: String,
    rt: f64,      // newest report's session time, to spot fresh reports
    pos: f64,     // estimated media position (s)
    len: Option<f64>,
    tick: Instant,
}

/// Newest (rt, cmt) sample and the length from YouTube's playback reports for one video.
fn yt_samples(stats: &BRegex, heap: &[u8], vid: &str) -> (Option<(f64, f64)>, Option<f64>) {
    let mut best: Option<(f64, f64)> = None;
    let mut len = None;
    let mut take = |rt: f64, cmt: f64| {
        if best.is_none_or(|b| rt > b.0) {
            best = Some((rt, cmt));
        }
    };
    for m in stats.find_iter(heap) {
        let u = pct_decode(&String::from_utf8_lossy(m.as_bytes()));
        let q: HashMap<&str, &str> = u.split_once('?').map(|x| x.1).unwrap_or("")
            .split('&').filter_map(|kv| kv.split_once('=')).collect();
        if q.get("docid") != Some(&vid) {
            continue;
        }
        if let Some(l) = q.get("len").and_then(|s| s.parse::<f64>().ok()) {
            len = Some(l);
        }
        let cmt = q.get("cmt").copied().unwrap_or("");
        if u.contains("/qoe?") {
            for pair in cmt.split(',') {   // qoe: "rt:cmt,rt:cmt,..."
                if let Some((r, c)) = pair.split_once(':') {
                    if let (Ok(r), Ok(c)) = (r.parse(), c.parse()) {
                        take(r, c);
                    }
                }
            }
        } else if let (Some(r), Ok(c)) = (q.get("rt").and_then(|s| s.parse().ok()), cmt.parse()) {
            take(r, c);
        }
    }
    (best, len)
}

impl YouTube {
    fn new() -> Self {
        YouTube {
            re: BRegex::new(r"(?-u)(start_time=\d+)?#/watch\?v=([A-Za-z0-9_-]{11})").unwrap(),
            stats: BRegex::new(r#"(?-u)api/stats/(?:watchtime|playback|qoe)\?[^\x00\s"]{0,1500}"#).unwrap(),
            cache: HashMap::new(),
            pos: None,
            lengths: HashMap::new(),
            last_vid: None,
        }
    }

    /// Length in seconds from YouTube's public player API (no account), cached; retried after 60 s.
    fn length(&mut self, vid: &str) -> Option<f64> {
        if let Some((len, at)) = self.lengths.get(vid) {
            if len.is_some() || at.elapsed() < Duration::from_secs(60) {
                return *len;
            }
        }
        let body = json!({"videoId": vid, "context": {"client": {"clientName": "WEB",
                          "clientVersion": "2.20250101.00.00", "hl": "en"}}}).to_string();
        let len = https("POST", "https://www.youtube.com/youtubei/v1/player?prettyPrint=false", Some(body.as_bytes()))
            .ok()
            .filter(|(s, _)| *s == 200)
            .and_then(|(_, b)| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v["videoDetails"]["lengthSeconds"].as_str().and_then(|s| s.parse::<f64>().ok()));
        self.lengths.insert(vid.to_string(), (len, Instant::now()));
        len
    }

    fn track_position(&mut self, heap: &[u8], vid: &str, playing: bool) -> (Option<f64>, Option<f64>) {
        let (sample, len) = yt_samples(&self.stats, heap, vid);
        let now = Instant::now();
        let t = match self.pos.take() {
            Some(mut t) if t.vid == vid => {
                if playing {
                    t.pos += now.duration_since(t.tick).as_secs_f64();
                }
                t.tick = now;
                if let Some((rt, cmt)) = sample.filter(|s| s.0 > t.rt) {
                    t.rt = rt;
                    t.pos = cmt; // fresh report from YouTube: resync
                }
                t.len = len.or(t.len);
                Some(t)
            }
            _ => sample.map(|(rt, cmt)| PosTrack { vid: vid.to_string(), rt, pos: cmt, len, tick: now }),
        };
        let out = t.as_ref().map(|t| (Some(t.len.map_or(t.pos, |l| t.pos.min(l))), t.len)).unwrap_or((None, len));
        self.pos = t;
        out
    }

    fn meta(&mut self, vid: &str) -> (Option<String>, Option<String>) {
        if let Some(m) = self.cache.get(vid) {
            return m.clone();
        }
        let url = format!("https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{}", vid);
        match get_json(&url) {
            Some(o) => {
                let m = (o["title"].as_str().map(String::from), o["author_name"].as_str().map(String::from));
                self.cache.insert(vid.to_string(), m.clone());
                m
            }
            None => (None, None), // retried next cycle
        }
    }

    /// `state`: the TV's playing/paused report for YouTube (from the ACB service).
    fn read(&mut self, state: Option<&'static str>) -> Option<Map<String, Value>> {
        let pid = pids().find(|p| fs::read_to_string(format!("/proc/{}/comm", p)).map(|c| c.trim() == "cobalt").unwrap_or(false))?;
        let heap = read_named(pid, "[heap]")?;
        let mut located = None;
        let mut any = None;
        for c in self.re.captures_iter(&heap) {
            let v = String::from_utf8_lossy(&c[2]).into_owned();
            if c.get(1).is_some() {
                located = Some(v.clone()); // the live page address
            }
            any = Some(v);
        }
        let mut out = Map::new();
        let found = located.or(any);
        let vid = match (found, &self.last_vid) {
            (Some(v), _) => v,
            // Page address briefly missing while YouTube rewrites it: keep the last id for 10 s.
            (None, Some((v, at))) if state == Some("playing") && at.elapsed() < Duration::from_secs(10) => v.clone(),
            _ => {
                out.insert("state".into(), "idle".into()); // browsing, not on a watch page
                return Some(out);
            }
        };
        if self.last_vid.as_ref().map(|l| &l.0) != Some(&vid) || state == Some("playing") {
            self.last_vid = Some((vid.clone(), Instant::now()));
        }
        let (title, channel) = self.meta(&vid);
        out.insert("title".into(), json!(title));
        out.insert("channel".into(), json!(channel));
        out.insert("picture".into(), json!(format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", vid)));
        out.insert("content_id".into(), json!(vid));
        let (estimate, stats_len) = self.track_position(&heap, &vid, state == Some("playing"));
        let len = stats_len.or_else(|| self.length(&vid));
        // Exact position from the video decoder; ignore it if it can't belong to this video.
        let decoded = decoder_time().filter(|t| len.is_none_or(|l| *t <= l + 5.0));
        let pos = decoded.or(estimate);
        if let Some(p) = pos {
            out.insert("position".into(), json!(p as i64));
        }
        if let Some(l) = len {
            out.insert("duration".into(), json!(l.round() as i64));
        }
        out.insert("state".into(), json!(state.unwrap_or("idle")));
        Some(out)
    }
}

// ------------------------------------------------------------------ Plex (renderer heaps)

#[derive(Clone)]
struct Report {
    key: String,
    state: String,
    time: i64,
    duration: i64,
}

struct Plex {
    pid: Option<u32>,
    last: Option<Report>,
    seen: Instant,
    meta: HashMap<String, Map<String, Value>>,
    tl: BRegex,
    fields: Vec<(&'static str, BRegex)>,
}

impl Plex {
    fn new() -> Self {
        let fields = ["type", "title", "grandparentTitle", "parentIndex", "index", "year"]
            .into_iter()
            .map(|k| (k, BRegex::new(&format!(r#"(?-u)"{}":(?:"((?:[^"\\\x00]|\\.){{1,200}})"|(\d+))"#, k)).unwrap()))
            .collect();
        Plex {
            pid: None,
            last: None,
            seen: Instant::now(),
            meta: HashMap::new(),
            tl: BRegex::new(r#"(?-u)/:/timeline\?[^\x00\s"]{0,700}"#).unwrap(),
            fields,
        }
    }

    fn find_pid(&mut self) -> Option<u32> {
        if let Some(p) = self.pid.filter(|p| alive(*p)) {
            return Some(p);
        }
        let mut best: Option<(u32, usize)> = None;
        for p in pids() {
            let c = cmdline(p);
            if !(c.contains("WebAppMgr") && c.contains("--type=renderer")) {
                continue;
            }
            let h = read_named(p, "[heap]").unwrap_or_default();
            let n = memmem::find_iter(&h, b"app.plex.tv").count() + 10 * memmem::find_iter(&h, b"/:/timeline?").count();
            if n > 0 && best.is_none_or(|b| n > b.1) {
                best = Some((p, n));
            }
        }
        self.pid = best.map(|b| b.0);
        self.meta.clear();
        self.pid
    }

    fn extract(&self, seg: &[u8]) -> Option<Map<String, Value>> {
        let mut info = Map::new();
        for (k, re) in &self.fields {
            if let Some(c) = re.captures(seg) {
                let v = match (c.get(1), c.get(2)) {
                    (Some(s), _) => json!(json_text(s.as_bytes())),
                    (_, Some(n)) => json!(String::from_utf8_lossy(n.as_bytes()).parse::<i64>().unwrap_or(0)),
                    _ => continue,
                };
                info.insert(k.to_string(), v);
            }
        }
        let ok_type = matches!(info.get("type").and_then(|t| t.as_str()), Some("episode" | "movie" | "clip" | "track"));
        (ok_type && info.contains_key("title")).then_some(info)
    }

    /// Metadata for one ratingKey from the JavaScript heap pages (plain search, newest pages first).
    fn lookup(&self, pid: u32, key: &str) -> Option<Map<String, Value>> {
        let needle = format!("\"ratingKey\":\"{}\"", key);
        let f = File::open(format!("/proc/{}/mem", pid)).ok()?;
        let mut pages: Vec<Region> = maps(pid)
            .into_iter()
            .filter(|r| r.perms.starts_with("rw") && r.name.is_empty() && matches!(r.end - r.start, 524288 | 2064384))
            .collect();
        pages.sort_by(|a, b| b.start.cmp(&a.start));
        let finder = memmem::Finder::new(needle.as_bytes());
        let any_key = memmem::Finder::new(b"\"ratingKey\":");
        for p in pages {
            let Some(d) = read_mem(&f, p.start, p.end) else { continue };
            for i in finder.find_iter(&d) {
                let after = i + needle.len();
                let nxt = any_key.find(&d[after..]).map(|j| after + j).unwrap_or(d.len());
                let fwd = &d[i..nxt.min(i + 3000)];
                let prv = memmem::rfind(&d[..i], b"\"ratingKey\":").map(|j| j + 1).unwrap_or(0);
                let back = &d[prv.max(i.saturating_sub(3000))..i];
                if let Some(m) = self.extract(fwd).or_else(|| self.extract(back)) {
                    return Some(m);
                }
            }
        }
        None
    }

    fn read(&mut self) -> Option<Map<String, Value>> {
        let pid = self.find_pid()?;
        let heap = read_named(pid, "[heap]").unwrap_or_default();
        let mut reps: Vec<Report> = self
            .tl
            .find_iter(&heap)
            .map(|m| {
                let u = String::from_utf8_lossy(m.as_bytes()).into_owned();
                let q: HashMap<&str, &str> = u.split_once('?').map(|x| x.1).unwrap_or("")
                    .split('&').filter_map(|kv| kv.split_once('=')).collect();
                Report {
                    key: q.get("ratingKey").map(|s| pct_decode(s)).unwrap_or_default(),
                    state: q.get("state").map(|s| pct_decode(s)).unwrap_or_default(),
                    time: q.get("time").and_then(|s| s.parse().ok()).unwrap_or(0),
                    duration: q.get("duration").and_then(|s| s.parse().ok()).unwrap_or(0),
                }
            })
            .filter(|r| !r.key.is_empty())
            .collect();
        if !reps.is_empty() {
            if let Some(last) = &self.last {
                let switching = reps.iter().any(|r| r.key != last.key) && reps.iter().any(|r| r.key == last.key);
                if switching {
                    reps.retain(|r| r.key != last.key); // prefer the new item
                }
            }
            self.last = reps.into_iter().max_by_key(|r| r.time);
            self.seen = Instant::now();
        }
        let mut out = Map::new();
        let last = match &self.last {
            Some(l) if self.seen.elapsed() < PLEX_STALE && l.state != "stopped" => l.clone(),
            _ => {
                out.insert("state".into(), "idle".into());
                return Some(out);
            }
        };
        if !self.meta.contains_key(&last.key) {
            if let Some(m) = self.lookup(pid, &last.key) {
                self.meta.insert(last.key.clone(), m);
            }
        }
        let meta = self.meta.get(&last.key).cloned().unwrap_or_default();
        let state = match last.state.as_str() {
            "buffering" => "playing",
            s => s,
        };
        out.insert("state".into(), json!(state));
        out.insert("content_id".into(), json!(last.key));
        out.insert("position".into(), json!(last.time / 1000));
        if last.duration > 0 {
            out.insert("duration".into(), json!(last.duration / 1000));
        }
        out.insert("title".into(), meta.get("title").cloned().unwrap_or(Value::Null));
        out.insert("media_type".into(), meta.get("type").cloned().unwrap_or(Value::Null));
        out.insert("year".into(), meta.get("year").cloned().unwrap_or(Value::Null));
        if meta.get("type").and_then(|t| t.as_str()) == Some("episode") {
            out.insert("series".into(), meta.get("grandparentTitle").cloned().unwrap_or(Value::Null));
            out.insert("season".into(), meta.get("parentIndex").cloned().unwrap_or(Value::Null));
            out.insert("episode".into(), meta.get("index").cloned().unwrap_or(Value::Null));
        }
        Some(out)
    }
}

// ------------------------------------------------------------------ main loop

struct Tv {
    cfg: Config,
    titles: HashMap<String, String>,
    yt: YouTube,
    plex: Plex,
}

const DETAIL_KEYS: [&str; 13] = ["title", "subtitle", "series", "season", "episode", "channel", "content_id",
                                 "picture", "position", "duration", "media_type", "year", "live"];

impl Tv {
    fn app_title(&mut self, id: &str) -> String {
        if !self.titles.contains_key(id) {
            let apps = luna("luna://com.webos.applicationManager/listApps", "{}");
            for a in apps["apps"].as_array().into_iter().flatten() {
                if let (Some(i), Some(t)) = (a["id"].as_str(), a["title"].as_str()) {
                    self.titles.insert(i.to_string(), t.to_string());
                }
            }
            self.titles.entry(id.to_string()).or_insert_with(|| id.to_string());
        }
        self.titles[id].clone()
    }

    fn acb_state(&self) -> Option<&'static str> {
        let r = luna(&self.cfg.acb_uri, "{}");
        for a in r["acbs"].as_array().into_iter().flatten() {
            match a["playStateNow"].as_str().map(|s| s.to_lowercase()).as_deref() {
                Some("playing") => return Some("playing"),
                Some("paused") => return Some("paused"),
                _ => {}
            }
        }
        None
    }

    fn snapshot(&mut self) -> Map<String, Value> {
        let app_id = luna("luna://com.webos.applicationManager/getForegroundAppInfo", "{}")["appId"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let mut snap = Map::new();
        snap.insert("app_id".into(), if app_id.is_empty() { Value::Null } else { json!(app_id) });
        let title = if app_id.is_empty() { Value::Null } else { json!(self.app_title(&app_id)) };
        snap.insert("app".into(), title);
        let detail = match app_id.as_str() {
            APP_OPEN => read_open(),
            APP_YT => {
                let st = self.acb_state();
                self.yt.read(st)
            }
            APP_PLEX => self.plex.read(),
            _ => None,
        };
        for (k, v) in detail.into_iter().flatten() {
            if !v.is_null() {
                snap.insert(k, v);
            }
        }
        if !snap.contains_key("state") {
            // YouTube, Netflix and other apps: ask the TV's media policy service.
            snap.insert("state".into(), json!(self.acb_state().unwrap_or("idle")));
        }
        if snap["state"] == "idle" {
            for k in DETAIL_KEYS {
                snap.remove(k); // nothing playing: no stale title
            }
        }
        snap
    }
}

// ------------------------------------------------------------------ outputs
//
// Reading (Tv::snapshot) is separate from delivering. The TV pushes to a Home Assistant webhook.
// Planned for the Homebrew Channel version: HA hands the webhook URL to the app via launch params
// (webostv.command -> system.launcher/launch, params.webhook_url), and the app saves it only after
// the user confirms on screen. Then `Webhook::new` takes that saved URL instead of config.json.

trait Output {
    /// Called with every fresh snapshot; the output decides what to do with it.
    fn update(&mut self, snap: &Map<String, Value>);
}

/// Push to a Home Assistant webhook on change, plus a heartbeat so the position stays fresh.
struct Webhook {
    url: String,
    heartbeat: Duration,
    sent: Option<Map<String, Value>>,
    sent_at: Instant,
}

impl Webhook {
    fn new(cfg: &Config) -> Self {
        Webhook {
            url: cfg.webhook_url.clone(),
            heartbeat: Duration::from_secs_f64(cfg.heartbeat),
            sent: None,
            sent_at: Instant::now(),
        }
    }
}

impl Output for Webhook {
    fn update(&mut self, snap: &Map<String, Value>) {
        let mut key = snap.clone();
        key.remove("position"); // position alone only goes out with the heartbeat
        let changed = self.sent.as_ref() != Some(&key);
        if !changed && self.sent_at.elapsed() < self.heartbeat {
            return;
        }
        match post_json(&self.url, &Value::Object(snap.clone())) {
            Ok(()) => {
                if changed {
                    log(&format!("sent: {}", Value::Object(snap.clone())));
                }
                self.sent = Some(key);
                self.sent_at = Instant::now();
            }
            Err(e) => log(&format!("send failed: {}", e)), // retried next cycle
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let once = args.iter().any(|a| a == "once");
    let config = args.iter().position(|a| a == "--config").and_then(|i| args.get(i + 1)).map(PathBuf::from);
    let cfg = load_config(config);
    let mut tv = Tv { cfg, titles: HashMap::new(), yt: YouTube::new(), plex: Plex::new() };

    if once {
        // Test mode: print one snapshot with timing, send nothing.
        let t = Instant::now();
        let s = tv.snapshot();
        println!("{}", serde_json::to_string_pretty(&Value::Object(s)).unwrap());
        eprintln!("snapshot took {} ms", t.elapsed().as_millis());
        return;
    }

    log(&format!("tv-now-playing started (interval {}s)", tv.cfg.interval));
    let mut out: Box<dyn Output> = Box::new(Webhook::new(&tv.cfg));
    loop {
        let t0 = Instant::now();
        let snap = tv.snapshot();
        out.update(&snap);
        if tv.cfg.debug {
            log(&format!("cycle {} ms", t0.elapsed().as_millis()));
        }
        let wait = Duration::from_secs_f64(tv.cfg.interval).saturating_sub(t0.elapsed());
        std::thread::sleep(wait.max(Duration::from_millis(200)));
    }
}
