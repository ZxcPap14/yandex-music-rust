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

/// Установленные браузеры на движке Chromium: (название, exe, слаг профиля).
pub fn browsers() -> Vec<(String, String, &'static str)> {
    let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
    let pf86 = std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".into());
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let axes: [(&str, &str, Vec<String>); 6] = [
        ("Google Chrome", "chrome", vec![
            format!(r"{pf}\Google\Chrome\Application\chrome.exe"),
            format!(r"{pf86}\Google\Chrome\Application\chrome.exe"),
            format!(r"{local}\Google\Chrome\Application\chrome.exe"),
        ]),
        ("Microsoft Edge", "edge", vec![
            format!(r"{pf86}\Microsoft\Edge\Application\msedge.exe"),
            format!(r"{pf}\Microsoft\Edge\Application\msedge.exe"),
            format!(r"{local}\Microsoft\Edge\Application\msedge.exe"),
        ]),
        ("Яндекс Браузер", "yandex", vec![
            format!(r"{local}\Yandex\YandexBrowser\Application\browser.exe"),
            format!(r"{pf}\Yandex\YandexBrowser\Application\browser.exe"),
            format!(r"{pf86}\Yandex\YandexBrowser\Application\browser.exe"),
        ]),
        ("Brave", "brave", vec![
            format!(r"{pf}\BraveSoftware\Brave-Browser\Application\brave.exe"),
            format!(r"{pf86}\BraveSoftware\Brave-Browser\Application\brave.exe"),
            format!(r"{local}\BraveSoftware\Brave-Browser\Application\brave.exe"),
        ]),
        ("Opera", "opera", vec![
            format!(r"{local}\Programs\Opera\opera.exe"),
            format!(r"{pf}\Opera\opera.exe"),
            format!(r"{local}\Opera Software\Opera Stable\opera.exe"),
        ]),
        ("Chromium", "chromium", vec![
            format!(r"{local}\Chromium\Application\chrome.exe"),
            format!(r"{pf}\Chromium\Application\chrome.exe"),
        ]),
    ];
    axes.into_iter()
        .filter_map(|(name, slug, paths)| {
            paths.into_iter().find(|p| std::path::Path::new(p).exists()).map(|p| (name.to_string(), p, slug))
        })
        .collect()
}

fn exe_for(browser: &str) -> Option<(String, String, String)> {
    let (name, path, slug) = browsers().into_iter().find(|(n, _, _)| n == browser)?;
    Some((name.to_string(), path, slug.to_string()))
}

fn http_targets() -> Result<Value, String> {
    let cli = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(1500))
        .pool_max_idle_per_host(0)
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

fn ws_cookies(ws_url: &str) -> Result<Vec<Value>, String> {
    let rest = ws_url.strip_prefix("ws://").ok_or("CDP: неожиданный адрес")?;
    let (host, path) = rest.split_once('/').ok_or("CDP: неожиданный адрес")?;
    let mut ws = Ws::connect(host, &format!("/{path}"))?;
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
    let mut list: Vec<(String, String)> = Vec::new();
    for c in cookies {
        let name = c["name"].as_str().unwrap_or("");
        let value = c["value"].as_str().unwrap_or("");
        let domain = c["domain"].as_str().unwrap_or("");
        if name.is_empty() || value.is_empty() {
            continue;
        }
        // Только домены, которые браузер сам шлёт на music.youtube.com: куки .google.com
        // с тем же именем (SID/HSID/SSID) имеют другие значения и ломают проверку входа.
        let rel = domain == "music.youtube.com" || domain == "youtube.com" || domain == "www.youtube.com" || domain.ends_with(".youtube.com");
        if !rel || list.iter().any(|(n, _)| n == name) {
            continue;
        }
        list.push((name.to_string(), value.to_string()));
    }
    let get = |n: &str| list.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
    let sapisid = get("SAPISID").or_else(|| get("__Secure-3PAPISID"))?;
    if get("SID").is_none() && get("__Secure-3PSID").is_none() {
        return None;
    }
    Some(YtAuth { cookies: list, sapisid, name: String::new() })
}

fn wait_login(child: &mut Child) -> Res<String> {
    let started = Instant::now();
    loop {
        if started.elapsed() > Duration::from_secs(300) {
            return Err("время ожидания входа истекло".into());
        }
        std::thread::sleep(Duration::from_millis(1200));
        let targets = match http_targets() {
            Ok(v) => v,
            Err(_) => {
                if matches!(child.try_wait(), Ok(Some(_))) && started.elapsed() > Duration::from_secs(6) {
                    return Err("окно Chrome закрыто до входа".into());
                }
                continue;
            }
        };
        let Some(ws_url) = targets
            .as_array()
            .and_then(|arr| arr.iter().filter(|t| t["type"] == "page").find_map(|t| t["webSocketDebuggerUrl"].as_str()))
        else {
            continue;
        };
        let Ok(cookies) = ws_cookies(ws_url) else { continue };
        let Some(auth) = build_auth(&cookies) else { continue };
        let Ok(name) = crate::yt::verify_auth(&auth) else { continue };
        let mut auth = auth;
        auth.name = name.clone();
        crate::sc::set_yt_auth(Some(auth));
        let _ = crate::config::log(format!("YouTube Music: вход выполнен ({name})"));
        return Ok(name);
    }
}

pub fn login(browser: &str) -> Res<String> {
    let (name, exe, slug) = exe_for(browser).ok_or("браузер не найден")?;
    let profile = crate::config::dir().join(format!("yt_{slug}"));
    let _ = std::fs::create_dir_all(&profile);
    let _ = crate::config::log(format!("YouTube Music: открываю {name} для входа"));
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
    kill_tree(child.id());
    let _ = child.wait();
    res
}
