//! Локальный HTTP-сервер для видео YouTube.
//!
//! ffmpeg по прямому URL googlevideo обрывается на ~4 МБ (провайдер/DPI режет длинные
//! соединения), а HLS-манифесты yt-dlp читает медленно (~10 fps). Поэтому отдаём ffmpeg
//! поток с `127.0.0.1`, сами качаем файл кусками по 512 КБ Range-запросами с повторами
//! и запасным путём через прокси (как в SoundCloud-стримере).

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

const CHUNK: usize = 512 * 1024;
const AHEAD: usize = 6;

struct State {
    chunks: HashMap<usize, Arc<Vec<u8>>>,
    inflight: HashSet<usize>,
    stop: bool,
}

type Shared = Arc<(Mutex<State>, Condvar)>;

pub struct VideoServer {
    port: u16,
    shared: Shared,
    stop: Arc<AtomicBool>,
}

impl VideoServer {
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/video.mp4", self.port)
    }
}

impl Drop for VideoServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.shared.0.lock().unwrap().stop = true;
        self.shared.1.notify_all();
    }
}

fn probe_size(url: &str) -> u64 {
    let try_one = |proxy: bool| -> Option<u64> {
        let mut b = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(6))
            .pool_max_idle_per_host(0);
        if proxy {
            b = b.proxy(reqwest::Proxy::all(crate::yt::PROXY).ok()?);
        }
        let cli = b.build().ok()?;
        let r = cli
            .get(url)
            .header(reqwest::header::RANGE, "bytes=0-0")
            .header(reqwest::header::ACCEPT, "*/*")
            .send()
            .ok()?;
        if let Some(cr) = r.headers().get("content-range").and_then(|v| v.to_str().ok()) {
            if let Some(total) = cr.rsplit('/').next().and_then(|s| s.trim().parse::<u64>().ok()) {
                return Some(total);
            }
        }
        r.headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
    };
    try_one(false).or_else(|| try_one(true)).unwrap_or(0)
}

fn fetch_range(url: &str, start: u64, end: u64, stop: &AtomicBool) -> Option<Vec<u8>> {
    let want = end.saturating_sub(start) + 1;
    let direct = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(6))
        .pool_max_idle_per_host(0)
        .build()
        .ok();
    let proxy = reqwest::blocking::Client::builder()
        .proxy(reqwest::Proxy::all(crate::yt::PROXY).ok()?)
        .timeout(Duration::from_secs(8))
        .pool_max_idle_per_host(0)
        .build()
        .ok();
    for attempt in 0..8u32 {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let use_proxy = attempt % 3 == 2;
        let cli = if use_proxy { proxy.as_ref() } else { direct.as_ref() };
        let Some(cli) = cli else { continue };
        let res: Result<Vec<u8>, String> = (|| {
            let r = cli
                .get(url)
                .header(reqwest::header::RANGE, format!("bytes={start}-{end}"))
                .header(reqwest::header::ACCEPT, "*/*")
                .timeout(Duration::from_secs(if use_proxy { 8 } else { 6 }))
                .send()
                .map_err(|e| e.to_string())?;
            if !r.status().is_success() {
                return Err(format!("http {}", r.status().as_u16()));
            }
            let b = r.bytes().map_err(|e| e.to_string())?;
            Ok(b.to_vec())
        })();
        if let Ok(b) = res {
            if b.len() as u64 == want {
                return Some(b);
            }
        }
        thread::sleep(Duration::from_millis(120 * (attempt as u64 + 1)));
    }
    None
}

fn spawn_fetch(shared: Shared, url: Arc<String>, total: u64, idx: usize, stop: Arc<AtomicBool>) {
    {
        let mut s = shared.0.lock().unwrap();
        if s.stop || s.chunks.contains_key(&idx) || !s.inflight.insert(idx) {
            return;
        }
    }
    let _ = thread::Builder::new().name("yt-chunk".into()).spawn(move || {
        let start = (idx * CHUNK) as u64;
        let end = ((idx + 1) * CHUNK - 1).min(total.saturating_sub(1) as usize) as u64;
        let data = fetch_range(&url, start, end, &stop).unwrap_or_default();
        let mut s = shared.0.lock().unwrap();
        s.inflight.remove(&idx);
        if !s.stop {
            s.chunks.insert(idx, Arc::new(data));
        }
        shared.1.notify_all();
    });
}

fn wait_chunk(shared: &Shared, url: &Arc<String>, total: u64, stop: &Arc<AtomicBool>, idx: usize) -> Arc<Vec<u8>> {
    let count = (total as usize + CHUNK - 1) / CHUNK;
    for i in idx..(idx + AHEAD).min(count) {
        spawn_fetch(shared.clone(), url.clone(), total, i, stop.clone());
    }
    let mut s = shared.0.lock().unwrap();
    loop {
        if let Some(c) = s.chunks.get(&idx) {
            return c.clone();
        }
        if s.stop || stop.load(Ordering::Relaxed) {
            return Arc::new(Vec::new());
        }
        s = shared.1.wait(s).unwrap();
    }
}

fn handle_conn(mut stream: TcpStream, shared: Shared, url: Arc<String>, total: u64, stop: Arc<AtomicBool>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let mut head = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        if head.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        match stream.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => {
                head.extend_from_slice(&tmp[..n]);
                if head.len() > 16384 {
                    return;
                }
            }
            Err(_) => return,
        }
    }
    let text = String::from_utf8_lossy(&head);
    let first = text.lines().next().unwrap_or("");
    let is_head = first.starts_with("HEAD ");
    if total == 0 {
        return;
    }
    let mut start = 0u64;
    let mut end = total - 1;
    let mut has_range = false;
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        if k.eq_ignore_ascii_case("range") {
            let Some(rest) = v.trim().strip_prefix("bytes=") else { continue };
            let mut parts = rest.split('-');
            if let Some(a) = parts.next().and_then(|s| s.trim().parse::<u64>().ok()) {
                start = a;
            }
            if let Some(b) = parts.next().and_then(|s| s.trim().parse::<u64>().ok()) {
                end = b.min(total - 1);
            }
            has_range = true;
        }
    }
    if start >= total || start > end {
        let _ = stream.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    }
    let headers = if has_range {
        format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            end - start + 1
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
        )
    };
    if stream.write_all(headers.as_bytes()).is_err() || is_head {
        return;
    }
    let mut pos = start;
    while pos <= end && !stop.load(Ordering::Relaxed) {
        let idx = (pos as usize) / CHUNK;
        let chunk = wait_chunk(&shared, &url, total, &stop, idx);
        if chunk.is_empty() {
            break;
        }
        let in_chunk = (pos as usize) - idx * CHUNK;
        if in_chunk >= chunk.len() {
            break;
        }
        let n = (chunk.len() - in_chunk).min((end - pos + 1) as usize);
        if stream.write_all(&chunk[in_chunk..in_chunk + n]).is_err() {
            break;
        }
        pos += n as u64;
    }
}

/// Поднимает локальный сервер для файла `url` размера `size` (0 — размер выясняется запросом).
pub fn serve(url: &str, size: u64) -> Result<VideoServer, String> {
    let total = if size > 0 { size } else { probe_size(url) };
    if total == 0 {
        return Err("YouTube видео: не удалось узнать размер видеофайла".into());
    }
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("YouTube видео: локальный сервер ({e})"))?;
    let port = listener.local_addr().map_err(|e| format!("YouTube видео: адрес сервера ({e})"))?.port();
    listener.set_nonblocking(true).map_err(|e| format!("YouTube видео: сервер ({e})"))?;
    let shared: Shared = Arc::new((Mutex::new(State { chunks: HashMap::new(), inflight: HashSet::new(), stop: false }), Condvar::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let sh2 = shared.clone();
    let st2 = stop.clone();
    let url_arc = Arc::new(url.to_string());
    thread::Builder::new()
        .name("yt-http".into())
        .spawn(move || loop {
            if st2.load(Ordering::Relaxed) {
                break;
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let sh = sh2.clone();
                    let u = url_arc.clone();
                    let st = st2.clone();
                    let _ = thread::Builder::new().name("yt-http-conn".into()).spawn(move || {
                        handle_conn(stream, sh, u, total, st);
                    });
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(25)),
                Err(_) => break,
            }
        })
        .map_err(|e| format!("YouTube видео: поток сервера ({e})"))?;
    Ok(VideoServer { port, shared, stop })
}
