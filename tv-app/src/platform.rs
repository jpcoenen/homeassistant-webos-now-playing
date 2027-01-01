use crate::playback::PlayState;
use serde_json::Value;
use std::fs::{self, File};
use std::collections::BTreeMap;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub(crate) fn luna(uri: &str, payload: &str) -> Value {
    Command::new("luna-send")
        .args(["-n", "1", "-w", "3000", uri, payload])
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|o| serde_json::from_slice(&o.stdout).ok())
        .unwrap_or(Value::Null)
}

pub(crate) fn foreground_app_id() -> Option<String> {
    luna("luna://com.webos.applicationManager/getForegroundAppInfo", "{}")["appId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
}

pub(crate) fn app_titles() -> Vec<(String, String)> {
    let apps = luna("luna://com.webos.applicationManager/listApps", "{}");
    apps["apps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| Some((a["id"].as_str()?.to_string(), a["title"].as_str()?.to_string())))
        .collect()
}

pub(crate) fn parse_acb_state(v: &Value) -> Option<PlayState> {
    for a in v["acbs"].as_array().into_iter().flatten() {
        match a["playStateNow"].as_str().map(|s| s.to_ascii_lowercase()).as_deref() {
            Some("playing") => return Some(PlayState::Playing),
            Some("paused") => return Some(PlayState::Paused),
            _ => {}
        }
    }
    None
}

/// The foreground app's state from `com.webos.media/getForegroundAppInfo`, which newer TVs have in
/// place of ACB. An app can hold several players: one that is playing answers for it.
pub(crate) fn parse_media_state(v: &Value) -> Option<PlayState> {
    let mut paused = None;
    for a in v["foregroundAppInfo"].as_array().into_iter().flatten() {
        match a["playState"].as_str().map(|s| s.to_ascii_lowercase()).as_deref() {
            Some("playing") => return Some(PlayState::Playing),
            Some("paused") => paused = Some(PlayState::Paused),
            _ => {}
        }
    }
    paused
}

/// Playing or paused, from ACB (webOS 4) or, where the TV has no ACB service (seen on webOS 6
/// and 9), from `com.webos.media`.
pub(crate) fn acb_state(acb_uri: &str) -> Option<PlayState> {
    static NO_ACB: AtomicBool = AtomicBool::new(false);
    if !NO_ACB.load(Ordering::Relaxed) {
        let v = luna(acb_uri, "{}");
        if v["acbs"].is_array() {
            diag("state", "acb");
            return parse_acb_state(&v);
        }
        if v["errorText"].as_str().is_some_and(|e| e.contains("Service does not exist")) {
            NO_ACB.store(true, Ordering::Relaxed);
        }
    }
    let v = luna("luna://com.webos.media/getForegroundAppInfo", "{}");
    let state = parse_media_state(&v);
    diag(
        "state",
        &match v["foregroundAppInfo"].as_array() {
            Some(l) => format!("media:{}", l.iter().filter_map(|a| a["playState"].as_str()).collect::<Vec<_>>().join("+")),
            None => format!("none:{}", v["errorText"].as_str().unwrap_or("no reply")),
        },
    );
    state
}

static DIAG: Mutex<BTreeMap<&'static str, String>> = Mutex::new(BTreeMap::new());

/// Note how something was found, for the log and the TV app's status screen. No titles or IDs.
pub(crate) fn diag(key: &'static str, value: &str) {
    if let Ok(mut d) = DIAG.lock() {
        d.insert(key, value.chars().take(60).collect());
    }
}

pub(crate) fn take_diag() -> String {
    let d = DIAG.lock().map(|mut d| std::mem::take(&mut *d)).unwrap_or_default();
    d.iter().map(|(k, v)| format!("{}={}", k, v)).collect::<Vec<_>>().join(" ")
}

/// Parse the newest decoded video frame timestamp from LG's `/proc/lxvdec/last_created/status`.
/// The proc file streams: a read starts with the tail of the previous record, then
/// `#ENDOFREAD_n` and a fresh record. The last timestamp line is the current one.
pub(crate) fn parse_decoder_time(s: &str) -> Option<f64> {
    let ns: u64 = s
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("current_decoded.timestamp="))?
        .trim()
        .parse()
        .ok()?;
    let secs = ns as f64 / 1e9;
    (secs > 0.0 && secs < 1e6).then_some(secs)
}

/// Media time of the newest decoded video frame, from LG's video decoder driver. The timestamps are
/// the stream's own (MSE) media times, so this is the real position, also after seeks. Read-only.
///
/// Tries `last_created` first, then falls back to active decoder directories (newest sequence id
/// first) because `last_created` can dangle after a short-lived preview/ad decoder closes.
pub(crate) fn decoder_time() -> Option<f64> {
    decoder_time_in(std::path::Path::new("/proc/lxvdec"))
}

fn decoder_time_in(root: &std::path::Path) -> Option<f64> {
    if let Ok(s) = fs::read_to_string(root.join("last_created/status")) {
        if let Some(secs) = parse_decoder_time(&s) {
            return Some(secs);
        }
    }
    let mut dirs: Vec<String> = fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            (name != "last_created").then_some(name)
        })
        .collect();
    dirs.sort_by(|a, b| b.cmp(a));
    for name in dirs {
        if let Ok(s) = fs::read_to_string(root.join(&name).join("status")) {
            if let Some(secs) = parse_decoder_time(&s) {
                return Some(secs);
            }
        }
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Region {
    pub start: u64,
    pub end: u64,
    pub perms: String,
    pub name: String,
}

pub(crate) fn parse_maps(s: &str) -> Vec<Region> {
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

pub(crate) fn maps(pid: u32) -> Vec<Region> {
    let s = fs::read_to_string(format!("/proc/{}/maps", pid)).unwrap_or_default();
    parse_maps(&s)
}

/// Read-only copy of part of another process's memory.
#[cfg(unix)]
pub(crate) fn read_mem(f: &File, start: u64, end: u64) -> Option<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let len = usize::try_from(end.checked_sub(start)?).ok()?;
    let mut buf = vec![0u8; len];
    f.read_exact_at(&mut buf, start).ok()?;
    Some(buf)
}

#[cfg(not(unix))]
pub(crate) fn read_mem(_f: &File, _start: u64, _end: u64) -> Option<Vec<u8>> {
    None
}

pub(crate) fn read_named(pid: u32, name: &str) -> Option<Vec<u8>> {
    let r = maps(pid).into_iter().find(|r| r.name == name && r.perms.starts_with('r'))?;
    let f = File::open(format!("/proc/{}/mem", pid)).ok()?;
    read_mem(&f, r.start, r.end)
}

pub(crate) fn pids() -> impl Iterator<Item = u32> {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
}

pub(crate) fn comm(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{}/comm", pid)).ok().map(|c| c.trim().to_string())
}

pub(crate) fn cmdline(pid: u32) -> String {
    fs::read(format!("/proc/{}/cmdline", pid))
        .map(|b| String::from_utf8_lossy(&b).replace('\0', " "))
        .unwrap_or_default()
}

pub(crate) fn exe_path(pid: u32) -> Option<String> {
    fs::read_link(format!("/proc/{}/exe", pid))
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExeStat {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub executable: bool,
}

#[cfg(unix)]
pub(crate) fn stat_exe(path: &std::path::Path) -> Option<ExeStat> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(path).ok()?;
    Some(ExeStat {
        dev: m.dev(),
        ino: m.ino(),
        size: m.len(),
        executable: m.is_file() && (m.mode() & 0o111) != 0,
    })
}

#[cfg(not(unix))]
pub(crate) fn stat_exe(_path: &std::path::Path) -> Option<ExeStat> {
    None
}

#[cfg(unix)]
pub(crate) fn self_exe() -> Option<(std::path::PathBuf, ExeStat)> {
    let raw = fs::read_link("/proc/self/exe").ok()?;
    let path = match raw.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(stripped) => std::path::PathBuf::from(stripped),
        None => raw,
    };
    let stat = stat_exe(&path)?;
    Some((path, stat))
}

#[cfg(not(unix))]
pub(crate) fn self_exe() -> Option<(std::path::PathBuf, ExeStat)> {
    None
}

#[cfg(unix)]
pub(crate) fn self_exe_deleted() -> bool {
    fs::read_link("/proc/self/exe")
        .ok()
        .is_some_and(|p| p.to_string_lossy().ends_with(" (deleted)"))
}

#[cfg(not(unix))]
pub(crate) fn self_exe_deleted() -> bool {
    false
}

/// Replace the current process image in-place with `path` and the original arguments.
/// Only returns on error.
#[cfg(unix)]
pub(crate) fn exec_replace(path: &std::path::Path, args: &[std::ffi::OsString]) -> std::io::Error {
    use std::os::unix::process::CommandExt;
    Command::new(path).args(args).exec()
}

#[cfg(not(unix))]
pub(crate) fn exec_replace(_path: &std::path::Path, _args: &[std::ffi::OsString]) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Unsupported, "exec_replace is Unix-only")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_acb_handles_states_and_case() {
        assert_eq!(
            parse_acb_state(&json!({"acbs": [{"playStateNow": "PLAYING"}]})),
            Some(PlayState::Playing)
        );
        assert_eq!(
            parse_acb_state(&json!({"acbs": [{"playStateNow": "stopped"}, {"playStateNow": "Paused"}]})),
            Some(PlayState::Paused)
        );
        assert_eq!(parse_acb_state(&json!({"acbs": [{"playStateNow": "stopped"}]})), None);
        assert_eq!(parse_acb_state(&Value::Null), None);
    }

    #[test]
    fn parse_media_prefers_the_player_that_is_playing() {
        let of = |v: Value| parse_media_state(&json!({"returnValue": true, "foregroundAppInfo": v}));
        assert_eq!(of(json!([{"playState": "paused"}, {"playState": "playing"}])), Some(PlayState::Playing));
        assert_eq!(of(json!([{"playState": "stopped"}, {"playState": "paused"}])), Some(PlayState::Paused));
        assert_eq!(of(json!([{"playState": "loaded"}])), None);
        assert_eq!(of(json!([])), None);
        assert_eq!(parse_media_state(&Value::Null), None);
    }

    #[test]
    fn parse_decoder_time_picks_newest_valid_timestamp() {
        let sample = "\
current_decoded.timestamp=12000000000
#ENDOFREAD_1
current_decoded.timestamp=45500000000
other=123
";
        assert_eq!(parse_decoder_time(sample), Some(45.5));
        assert_eq!(parse_decoder_time("current_decoded.timestamp=0\n"), None);
        assert_eq!(parse_decoder_time("current_decoded.timestamp=1000000000000000\n"), None);
        assert_eq!(parse_decoder_time("no timestamp here"), None);
    }

    #[test]
    fn decoder_time_falls_back_when_last_created_is_missing() {
        let root = std::env::temp_dir().join(format!("lxvdec_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("00000000_old")).unwrap();
        fs::create_dir_all(root.join("00000116_active")).unwrap();
        fs::write(root.join("00000000_old/status"), "current_decoded.timestamp=0\n").unwrap();
        fs::write(root.join("00000116_active/status"), "current_decoded.timestamp=555133000000\n").unwrap();

        assert_eq!(decoder_time_in(&root), Some(555.133));

        // When last_created has a valid timestamp, it wins over older directories.
        fs::create_dir_all(root.join("last_created")).unwrap();
        fs::write(root.join("last_created/status"), "current_decoded.timestamp=12500000000\n").unwrap();
        assert_eq!(decoder_time_in(&root), Some(12.5));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_maps_extracts_named_and_anonymous_regions() {
        let sample = "\
00400000-00410000 r-xp 00000000 08:01 1234 /usr/bin/app
01000000-01080000 rw-p 00000000 00:00 0 [heap]
b0000000-b0080000 rw-p 00000000 00:00 0
malformed-line
";
        let regions = parse_maps(sample);
        assert_eq!(
            regions,
            vec![
                Region { start: 0x0040_0000, end: 0x0041_0000, perms: "r-xp".into(), name: "/usr/bin/app".into() },
                Region { start: 0x0100_0000, end: 0x0108_0000, perms: "rw-p".into(), name: "[heap]".into() },
                Region { start: 0xb000_0000, end: 0xb008_0000, perms: "rw-p".into(), name: "".into() },
            ]
        );
    }
}
