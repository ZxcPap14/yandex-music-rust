//! Вход в YouTube Music через окно Chrome: запускаем Chrome с отдельным профилем
//! (`%APPDATA%\music-rust\yt_chrome`) и отладочным портом, ждём, пока пользователь
//! войдёт в Google, забираем куки через CDP (WebSocket на 127.0.0.1) и сохраняем их
//! в sc.json. После успешного входа окно Chrome закрываем.

use crate::api::Res;
use crate::yt::YtAuth;
use base64::Engine as _;
use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 9333;

/// Все установленные на ПК Chromium-браузеры: (название, exe, слаг профиля).
/// Не фиксированный список: читаем реестр `Clients\StartMenuInternet` (HKLM/HKCU/32-bit),
/// где регистрируются установленные браузеры, и оставляем совместимые с CDP.
pub fn browsers() -> Vec<(String, String, String)> {
    static CACHE: std::sync::OnceLock<Vec<(String, String, String)>> = std::sync::OnceLock::new();
    CACHE.get_or_init(detect_browsers).clone()
}

fn detect_browsers() -> Vec<(String, String, String)> {
    let mut raw: Vec<(String, String)> = Vec::new();
    for key in [
        r"HKLM\SOFTWARE\Clients\StartMenuInternet",
        r"HKLM\SOFTWARE\WOW6432Node\Clients\StartMenuInternet",
        r"HKCU\SOFTWARE\Clients\StartMenuInternet",
    ] {
        export_browsers_key(key, &mut raw);
    }
    let mut out: Vec<(String, String, String)> = Vec::new();
    for (name, exe) in raw {
        let low = exe.to_lowercase();
        if out.iter().any(|(_, e, _)| e.to_lowercase() == low) || !is_chromium(&exe) {
            continue;
        }
        let stem = std::path::Path::new(&exe).file_stem().and_then(|s| s.to_str()).unwrap_or("browser");
        let slug: String = stem
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
            .collect();
        let display = if name.trim().is_empty() { stem.to_string() } else { name };
        out.push((display, exe, slug));
    }
    out
}

/// Chromium-движок выдаёт наличие `icudtl.dat`/`chrome_elf.dll` рядом с exe или в подпапке версии.
fn is_chromium(exe: &str) -> bool {
    let path = std::path::Path::new(exe);
    let Some(dir) = path.parent() else { return false };
    let marks = ["icudtl.dat", "chrome_elf.dll", "v8_context_snapshot.bin"];
    if marks.iter().any(|m| dir.join(m).exists()) {
        return true;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    rd.flatten().any(|e| {
        let p = e.path();
        p.is_dir() && marks.iter().any(|m| p.join(m).exists())
    })
}

fn unescape_reg(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(n) = chars.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Экспорт ветки реестра в UTF-16LE `.reg` и разбор пар «браузер → команда запуска».
fn export_browsers_key(key: &str, out: &mut Vec<(String, String)>) {
    let file = std::env::temp_dir().join(format!("music-rust-browsers-{}.reg", std::process::id()));
    let file_s = file.to_string_lossy().into_owned();
    let ok = Command::new("reg")
        .args(["export", key, file_s.as_str(), "/y"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        return;
    }
    let bytes = std::fs::read(&file).unwrap_or_default();
    let _ = std::fs::remove_file(&file);
    if bytes.len() < 2 {
        return;
    }
    let text = if bytes[0] == 0xff && bytes[1] == 0xfe {
        let units: Vec<u16> = bytes[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let marker = "\\Clients\\StartMenuInternet\\";
    let mut names: Vec<(String, String)> = Vec::new();
    let mut cmds: Vec<(String, String)> = Vec::new();
    let mut cur_display: Option<String> = None;
    let mut cur_cmd: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            cur_display = None;
            cur_cmd = None;
            let Some(pos) = sec.find(marker) else { continue };
            let rest = &sec[pos + marker.len()..];
            if let Some((name, tail)) = rest.split_once('\\') {
                if tail.eq_ignore_ascii_case("shell\\open\\command") {
                    cur_cmd = Some(name.to_string());
                }
            } else if !rest.is_empty() {
                cur_display = Some(rest.to_string());
            }
        } else if let Some(v) = line.strip_prefix("@=") {
            let raw = v.trim();
            let inner = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(raw);
            let val = unescape_reg(inner);
            if let Some(k) = &cur_display {
                names.push((k.clone(), val));
            } else if let Some(k) = &cur_cmd {
                let exe = if let Some(rest) = val.strip_prefix('"') {
                    rest.split('"').next().unwrap_or("")
                } else {
                    val.split_whitespace().next().unwrap_or("")
                };
                if !exe.is_empty() {
                    cmds.push((k.clone(), exe.to_string()));
                }
            }
        }
    }
    for (key_name, exe) in cmds {
        if !std::path::Path::new(&exe).is_file() {
            continue;
        }
        let display = names
            .iter()
            .find(|(k, _)| *k == key_name)
            .map(|(_, v)| v.clone())
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(key_name);
        out.push((display, exe));
    }
}

fn exe_for(browser: &str) -> Option<(String, String, String)> {
    browsers().into_iter().find(|(n, _, _)| n == browser)
}

/// Opera в реестре указывает на `launcher.exe`: он запускает браузер и сразу выходит,
/// а аргументы CDP через него могут не дойти. Берём настоящий `opera.exe` (самая свежая версия).
fn launch_exe(exe: &str) -> std::path::PathBuf {
    let path = std::path::Path::new(exe);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    if stem != "launcher" {
        return path.to_path_buf();
    }
    let Some(dir) = path.parent() else { return path.to_path_buf() };
    let mut best: Option<(Vec<u64>, std::path::PathBuf)> = None;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let d = e.path();
            let Some(dname) = d.file_name().and_then(|s| s.to_str()) else { continue };
            if !d.is_dir() || !dname.starts_with(|c: char| c.is_ascii_digit()) {
                continue;
            }
            let cand = d.join("opera.exe");
            if !cand.is_file() {
                continue;
            }
            let ver: Vec<u64> = dname
                .split(|c: char| !c.is_ascii_digit())
                .filter(|s| !s.is_empty())
                .filter_map(|s| s.parse().ok())
                .collect();
            if !ver.is_empty() && best.as_ref().map_or(true, |(v, _)| &ver > v) {
                best = Some((ver, cand));
            }
        }
    }
    if let Some((_, p)) = best {
        return p;
    }
    let root = dir.join("opera.exe");
    if root.is_file() {
        return root;
    }
    path.to_path_buf()
}

fn http_targets() -> Result<Value, String> {
    let cli = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(1500))
        .pool_max_idle_per_host(0)
        .no_proxy()
        .build()
        .map_err(|e| e.to_string())?;
    let r = cli.get(format!("http://127.0.0.1:{PORT}/json")).send().map_err(|e| e.to_string())?;
    r.json::<Value>().map_err(|e| e.to_string())
}

fn kill_tree(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Минимальный клиент WebSocket для одного запроса `Network.getAllCookies`.
struct Ws {
    stream: TcpStream,
    pending: Vec<u8>,
}

impl Ws {
    fn connect(host: &str, path: &str) -> Result<Ws, String> {
        let mut stream = TcpStream::connect(host).map_err(|e| format!("CDP: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0) as u128;
        let mut key_bytes = [0u8; 16];
        key_bytes.copy_from_slice(&nanos.to_le_bytes());
        let key = base64::engine::general_purpose::STANDARD.encode(key_bytes);
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).map_err(|e| format!("CDP: {e}"))?;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                if !head.contains(" 101 ") {
                    return Err("CDP: сервер не переключился на WebSocket".into());
                }
                buf.drain(..pos + 4);
                break;
            }
            let n = stream.read(&mut tmp).map_err(|e| format!("CDP: {e}"))?;
            if n == 0 {
                return Err("CDP: соединение закрыто".into());
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() > 16384 {
                return Err("CDP: слишком длинный ответ".into());
            }
        }
        Ok(Ws { stream, pending: buf })
    }

    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), String> {
        let mut off = 0;
        if !self.pending.is_empty() {
            let take = self.pending.len().min(out.len());
            out[..take].copy_from_slice(&self.pending[..take]);
            self.pending.drain(..take);
            off = take;
        }
        if off < out.len() {
            self.stream.read_exact(&mut out[off..]).map_err(|e| format!("CDP: {e}"))?;
        }
        Ok(())
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mask = [0x37u8, 0xfa, 0x21, 0x3d];
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        if payload.len() < 126 {
            frame.push(0x80 | payload.len() as u8);
        } else if payload.len() <= 0xffff {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.stream.write_all(&frame).map_err(|e| format!("CDP: {e}"))
    }

    fn read_message(&mut self) -> Result<String, String> {
        let mut msg = Vec::new();
        loop {
            let mut h = [0u8; 2];
            self.read_exact(&mut h)?;
            let fin = h[0] & 0x80 != 0;
            let opcode = h[0] & 0x0f;
            let masked = h[1] & 0x80 != 0;
            let mut len = (h[1] & 0x7f) as usize;
            if len == 126 {
                let mut b = [0u8; 2];
                self.read_exact(&mut b)?;
                len = u16::from_be_bytes(b) as usize;
            } else if len == 127 {
                let mut b = [0u8; 8];
                self.read_exact(&mut b)?;
                len = u64::from_be_bytes(b) as usize;
            }
            let mut mask = [0u8; 4];
            if masked {
                self.read_exact(&mut mask)?;
            }
            if len > 16 * 1024 * 1024 || msg.len().saturating_add(len) > 24 * 1024 * 1024 {
                return Err("CDP: слишком большое сообщение".into());
            }
            let mut payload = vec![0u8; len];
            self.read_exact(&mut payload)?;
            if masked {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
            match opcode {
                0x9 => {
                    // ping → pong
                    let _ = self.send_frame(0xa, &payload);
                }
                0x8 => return Err("CDP: соединение закрыто".into()),
                0x1 | 0x2 | 0x0 => {
                    msg.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(msg).map_err(|e| format!("CDP: {e}"));
                    }
                }
                _ => {}
            }
        }
    }
}

fn ws_connect_url(ws_url: &str) -> Result<Ws, String> {
    let rest = ws_url.strip_prefix("ws://").ok_or("CDP: неожиданный адрес")?;
    let (host, path) = rest.split_once('/').ok_or("CDP: неожиданный адрес")?;
    Ws::connect(host, &format!("/{path}"))
}

fn ws_cookies(ws_url: &str) -> Result<Vec<Value>, String> {
    let mut ws = ws_connect_url(ws_url)?;
    ws.send_frame(0x1, br#"{"id":1,"method":"Network.getAllCookies"}"#)?;
    for _ in 0..20 {
        let text = ws.read_message()?;
        let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
        if v.get("id").and_then(|x| x.as_u64()) != Some(1) {
            continue;
        }
        if let Some(arr) = v.pointer("/result/cookies").and_then(|c| c.as_array()) {
            return Ok(arr.clone());
        }
        return Err("CDP: запрос кук отклонён".into());
    }
    Err("CDP: нет ответа на запрос кук".into())
}

fn build_auth(cookies: &[Value]) -> Option<YtAuth> {
    let mut cands: Vec<(u8, String, String)> = Vec::new();
    for c in cookies {
        let name = c["name"].as_str().unwrap_or("");
        let value = c["value"].as_str().unwrap_or("");
        let domain = c["domain"].as_str().unwrap_or("");
        if name.is_empty() || value.is_empty() {
            continue;
        }
        // Только домены, которые браузер сам шлёт на music.youtube.com: куки .google.com
        // с тем же именем (SID/HSID/SSID) имеют другие значения и ломают проверку входа.
        let rank = if domain == "music.youtube.com" {
            0
        } else if domain == "youtube.com" || domain == "www.youtube.com" {
            1
        } else if domain.ends_with(".youtube.com") {
            2
        } else {
            continue;
        };
        cands.push((rank, name.to_string(), value.to_string()));
    }
    // Порядок getAllCookies не гарантирован: сначала берём куки music.youtube.com.
    cands.sort_by_key(|c| c.0);
    let mut list: Vec<(String, String)> = Vec::new();
    for (_, name, value) in cands {
        if !list.iter().any(|(n, _)| n == &name) {
            list.push((name, value));
        }
    }
    let get = |n: &str| list.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
    let sapisid = get("SAPISID").or_else(|| get("__Secure-3PAPISID"))?;
    if get("SID").is_none() && get("__Secure-3PSID").is_none() {
        return None;
    }
    Some(YtAuth { cookies: list, sapisid, name: String::new() })
}

fn cookie_hint(cookies: &[Value]) -> String {
    let mut names: Vec<String> = cookies
        .iter()
        .filter_map(|c| {
            let name = c["name"].as_str()?;
            let domain = c["domain"].as_str().unwrap_or("");
            let yt = domain == "music.youtube.com"
                || domain == "youtube.com"
                || domain == "www.youtube.com"
                || domain.ends_with(".youtube.com");
            (yt && !name.is_empty()).then(|| name.to_string())
        })
        .collect();
    names.sort();
    names.dedup();
    let has = |n: &str| names.iter().any(|x| x == n);
    format!(
        "куки youtube: {}; SAPISID={} __Secure-3PAPISID={} SID={} __Secure-3PSID={}",
        names.len(),
        has("SAPISID"),
        has("__Secure-3PAPISID"),
        has("SID"),
        has("__Secure-3PSID")
    )
}

fn wait_login(child: &mut Child) -> Res<String> {
    let started = Instant::now();
    let mut ever_port = false;
    let mut last_note = String::new();
    let mut note = |s: String| {
        if s != last_note {
            let _ = crate::config::log(format!("YouTube Music: {s}"));
            last_note = s;
        }
    };
    loop {
        if started.elapsed() > Duration::from_secs(300) {
            return Err("время ожидания входа истекло".into());
        }
        std::thread::sleep(Duration::from_millis(1200));
        let targets = match http_targets() {
            Ok(v) => {
                ever_port = true;
                v
            }
            Err(e) => {
                note(format!("CDP недоступен: {e}"));
                // launcher (Opera) выходит сразу после запуска браузера — даём ему время поднять порт
                if (ever_port || started.elapsed() > Duration::from_secs(30))
                    && matches!(child.try_wait(), Ok(Some(_)))
                {
                    return Err("окно браузера закрыто до входа".into());
                }
                continue;
            }
        };
        let Some(ws_url) = targets
            .as_array()
            .and_then(|arr| arr.iter().filter(|t| t["type"] == "page").find_map(|t| t["webSocketDebuggerUrl"].as_str()))
        else {
            note("CDP: нет вкладки для чтения кук".into());
            continue;
        };
        let cookies = match ws_cookies(ws_url) {
            Ok(c) => c,
            Err(e) => {
                note(format!("куки через CDP: {e}"));
                continue;
            }
        };
        let Some(auth) = build_auth(&cookies) else {
            note(format!("вход не найден ({}; всего кук: {})", cookie_hint(&cookies), cookies.len()));
            continue;
        };
        match crate::yt::verify_auth(&auth) {
            Ok(name) => {
                let mut auth = auth;
                auth.name = name.clone();
                crate::sc::set_yt_auth(Some(auth));
                let _ = crate::config::log(format!("YouTube Music: вход выполнен ({name})"));
                return Ok(name);
            }
            Err(e) => note(format!("проверка входа: {e}")),
        }
    }
}

pub fn login(browser: &str) -> Res<String> {
    let (name, exe, slug) = exe_for(browser).ok_or("браузер не найден")?;
    let exe = launch_exe(&exe);
    let profile = crate::config::dir().join(format!("yt_{slug}"));
    let _ = std::fs::create_dir_all(&profile);
    let _ = crate::config::log(format!("YouTube Music: открываю {name} ({}) для входа", exe.display()));
    let mut cmd = Command::new(&exe);
    cmd.args([
        format!("--remote-debugging-port={PORT}"),
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--window-size=1000,780".into(),
        "https://music.youtube.com/".into(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| format!("{name} не запустился ({e})"))?;
    let res = wait_login(&mut child);
    if res.is_err() {
        let _ = crate::config::log(format!("YouTube Music: вход не выполнен: {}", res.as_ref().unwrap_err()));
    }
    close_browser_via_cdp();
    kill_tree(child.id());
    let _ = child.wait();
    res
}

/// Закрыть окно браузера нашего профиля, даже если запускался launcher и его pid уже мёртв.
fn close_browser_via_cdp() {
    let Ok(cli) = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(1500))
        .no_proxy()
        .build()
    else {
        return;
    };
    let Ok(r) = cli.get(format!("http://127.0.0.1:{PORT}/json/version")).send() else { return };
    let Ok(v) = r.json::<Value>() else { return };
    let Some(url) = v["webSocketDebuggerUrl"].as_str() else { return };
    if let Ok(mut ws) = ws_connect_url(url) {
        let _ = ws.send_frame(0x1, br#"{"id":1,"method":"Browser.close"}"#);
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_resolves_newest_opera() {
        let dir = std::env::temp_dir().join(format!("mr-launch-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for v in ["75.0.3969.279", "110.0.5130.64", "not-version"] {
            std::fs::create_dir_all(dir.join(v)).unwrap();
        }
        std::fs::write(dir.join("launcher.exe"), b"").unwrap();
        std::fs::write(dir.join("opera.exe"), b"").unwrap();
        std::fs::write(dir.join("75.0.3969.279").join("opera.exe"), b"").unwrap();
        std::fs::write(dir.join("110.0.5130.64").join("opera.exe"), b"").unwrap();
        let got = launch_exe(dir.join("launcher.exe").to_str().unwrap());
        assert_eq!(got, dir.join("110.0.5130.64").join("opera.exe"));
        let chrome = dir.join("chrome.exe");
        std::fs::write(&chrome, b"").unwrap();
        assert_eq!(launch_exe(chrome.to_str().unwrap()), chrome);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
