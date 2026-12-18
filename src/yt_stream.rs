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
use std::time::{Duration, Instant};

const CHUNK: usize = 512 * 1024;
const AHEAD: usize = 4;
/// Сколько кусков позади читаемой позиции ещё держим в памяти (остальное выкидываем).
const KEEP_BEHIND: usize = 2;

/// Досрочное получение свежего URL видео (когда googlevideo ответил 403).
pub type Refresh = Arc<dyn Fn() -> Option<String> + Send + Sync>;

struct State {
    chunks: HashMap<usize, Arc<Vec<u8>>>,
    inflight: HashSet<usize>,
    fails: HashMap<usize, u32>,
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
    let fetch = |cli: &reqwest::blocking::Client| -> Option<u64> {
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
    if !crate::yt::forced_proxy() {
        if let Ok(cli) = crate::yt::direct_client(url, Duration::from_secs(4), Duration::from_secs(6)) {
            if let Some(total) = fetch(&cli) {
                return total;
            }
        }
    }
    if let Some(proxy_url) = crate::yt::proxy_url() {
        if let Ok(proxy) = reqwest::Proxy::all(&proxy_url) {
            if let Ok(cli) = crate::http_tls::builder()
                .proxy(proxy)
                .timeout(Duration::from_secs(6))
                .pool_max_idle_per_host(0)
                .build()
            {
                if let Some(total) = fetch(&cli) {
                    return total;
                }
            }
        }
    }
    0
}

fn fetch_range(
    url: &Mutex<String>,
    start: u64,
    end: u64,
    stop: &AtomicBool,
    refresh: Option<&Refresh>,
    refresh_gate: &Mutex<()>,
) -> Option<Vec<u8>> {
    let want = end.saturating_sub(start) + 1;
    let forced = crate::yt::forced_proxy();
    let proxy_url = crate::yt::proxy_url();
    let proxy = proxy_url.as_deref().and_then(|u| {
        crate::http_tls::builder()
            .proxy(reqwest::Proxy::all(u).ok()?)
            .timeout(Duration::from_secs(8))
            .pool_max_idle_per_host(0)
            .build()
            .ok()
    });
    let attempts = 6u32;
    let mut last_err = String::from("нет попыток");
    let mut refreshed = false;
    for attempt in 0..attempts {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let attempt_start = Instant::now();
        // В режиме «прокси» — всегда через прокси; в «авто» прокси не чаще каждой третьей
        // попытки и только если он реально слушает порт (остальные попытки прямые).
        let use_proxy = if forced { true } else { attempt % 3 == 2 && proxy.is_some() };
        let current = url.lock().unwrap().clone();
        // Прямой клиент идёт через системный TLS (Schannel) — rustls к googlevideo на DPI-сетях нестабилен.
        let direct = if use_proxy {
            None
        } else {
            crate::yt::direct_client(&current, Duration::from_secs(4), Duration::from_secs(6)).ok()
        };
        let cli = if use_proxy { proxy.as_ref() } else { direct.as_ref() };
        let Some(cli) = cli else {
            last_err = "клиент не создан".into();
            continue;
        };
        let mut forbidden = false;
        let res: Result<Vec<u8>, String> = (|| {
            let r = cli
                .get(&current)
                .header(reqwest::header::RANGE, format!("bytes={start}-{end}"))
                .header(reqwest::header::ACCEPT, "*/*")
                .send()
                .map_err(|e| e.without_url().to_string())?;
            if !r.status().is_success() {
                forbidden = r.status().as_u16() == 403;
                return Err(format!("http {}", r.status().as_u16()));
            }
            let b = r.bytes().map_err(|e| e.without_url().to_string())?;
            Ok(b.to_vec())
        })();
        let ms = attempt_start.elapsed().as_millis();
        match res {
            Ok(b) if b.len() as u64 == want => {
                if attempt > 0 || ms > 1200 {
                    let _ = crate::config::log(format!(
                        "YouTube stream: кусок {start}-{end} {ms} мс, попытка {n}, {via}",
                        n = attempt + 1,
                        via = if use_proxy { "прокси" } else { "напрямую" }
                    ));
                }
                return Some(b);
            }
            Ok(b) => last_err = format!("короткий ответ {}/{}", b.len(), want),
            Err(e) => last_err = e,
        }
        let _ = crate::config::log(format!(
            "YouTube stream: кусок {start}-{end} попытка {} не удалась за {ms} мс ({}): {last_err}",
            attempt + 1,
            if use_proxy { "прокси" } else { "напрямую" }
        ));
        // 403 = ссылка на googlevideo протухла: один раз берём свежую и сразу повторяем.
        // Потоки с 403 ждут друг друга: иначе несколько кусков разом запускают yt-dlp.
        if forbidden && !refreshed {
            refreshed = true;
            let _wait = refresh_gate.lock().unwrap();
            if *url.lock().unwrap() != current {
                // Пока ждали, ссылку уже обновил другой поток.
                continue;
            }
            if let Some(fresh) = refresh.and_then(|f| f()) {
                let _ = crate::config::log(format!(
                    "YouTube stream: 403 — повторное получение ссылки, кусок {start}-{end}, попытка {}",
                    attempt + 1
                ));
                *url.lock().unwrap() = fresh;
                continue;
            }
        }
        let jitter = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_millis() as u64 % 150)
            .unwrap_or(0);
        let backoff = if forbidden { 250 } else { 150 * (attempt as u64 + 1) + jitter };
        thread::sleep(Duration::from_millis(backoff));
    }
    let _ = crate::config::log(format!("YouTube stream: кусок {start}-{end} не скачан за {attempts} попыток: {last_err}"));
    None
}

fn spawn_fetch(
    shared: Shared,
    url: Arc<Mutex<String>>,
    total: u64,
    idx: usize,
    stop: Arc<AtomicBool>,
    refresh: Option<Refresh>,
    gate: Arc<Mutex<()>>,
) {
    {
        let mut s = shared.0.lock().unwrap();
        if s.stop || s.chunks.contains_key(&idx) || !s.inflight.insert(idx) {
            return;
        }
    }
    let fallback = shared.clone();
    let spawned = thread::Builder::new().name("yt-chunk".into()).spawn(move || {
        let start = (idx * CHUNK) as u64;
        let end = ((idx + 1) * CHUNK - 1).min(total.saturating_sub(1) as usize) as u64;
        let data = fetch_range(&url, start, end, &stop, refresh.as_ref(), &gate);
        let mut s = shared.0.lock().unwrap();
        s.inflight.remove(&idx);
        if !s.stop {
            if let Some(d) = data {
                s.chunks.insert(idx, Arc::new(d));
                s.fails.remove(&idx);
            } else {
                *s.fails.entry(idx).or_insert(0) += 1;
            }
        }
        shared.1.notify_all();
    });
    if spawned.is_err() {
        let mut s = fallback.0.lock().unwrap();
        s.inflight.remove(&idx);
        *s.fails.entry(idx).or_insert(0) += 1;
        fallback.1.notify_all();
    }
}

fn wait_chunk(
    shared: &Shared,
    url: &Arc<Mutex<String>>,
    total: u64,
    stop: &Arc<AtomicBool>,
    idx: usize,
    refresh: &Option<Refresh>,
    gate: &Arc<Mutex<()>>,
) -> Option<Arc<Vec<u8>>> {
    let count = (total as usize + CHUNK - 1) / CHUNK;
    loop {
        {
            let mut s = shared.0.lock().unwrap();
            if let Some(c) = s.chunks.get(&idx) {
                return Some(c.clone());
            }
            if s.stop || stop.load(Ordering::Relaxed) {
                return None;
            }
            // Два подряд неудачных раунда — отдаём обрыв, чтобы не крутить
            // поток и ffmpeg бесконечно; следующее соединение начнёт с чистого счётчика.
            if s.fails.get(&idx).copied().unwrap_or(0) >= 2 {
                s.fails.remove(&idx);
                return None;
            }
        }
        for i in idx..(idx + AHEAD).min(count) {
            spawn_fetch(shared.clone(), url.clone(), total, i, stop.clone(), refresh.clone(), gate.clone());
        }
        let s = shared.0.lock().unwrap();
        if s.chunks.contains_key(&idx) {
            continue;
        }
        if s.stop || stop.load(Ordering::Relaxed) {
            return None;
        }
        let _ = shared.1.wait_timeout(s, Duration::from_millis(400)).unwrap();
    }
}

fn handle_conn(
    mut stream: TcpStream,
    shared: Shared,
    url: Arc<Mutex<String>>,
    total: u64,
    stop: Arc<AtomicBool>,
    refresh: Option<Refresh>,
    gate: Arc<Mutex<()>>,
) {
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
    let _ = crate::config::log(format!("YouTube stream: запрос {first} bytes={start}-{end} (из {total})"));
    if stream.write_all(headers.as_bytes()).is_err() || is_head {
        return;
    }
    let mut pos = start;
    let mut reason = "до конца";
    while pos <= end && !stop.load(Ordering::Relaxed) {
        let idx = (pos as usize) / CHUNK;
        let Some(chunk) = wait_chunk(&shared, &url, total, &stop, idx, &refresh, &gate) else {
            reason = "остановлен/нет куска";
            break;
        };
        let in_chunk = (pos as usize) - idx * CHUNK;
        if in_chunk >= chunk.len() {
            reason = "кусок короче ожидаемого";
            break;
        }
        let n = (chunk.len() - in_chunk).min((end - pos + 1) as usize);
        if stream.write_all(&chunk[in_chunk..in_chunk + n]).is_err() {
            reason = "клиент закрыл соединение";
            break;
        }
        pos += n as u64;
        // Память: держим только окно вокруг читаемой позиции; выкинутое при перемотке
        // назад докачается заново (spawn_fetch не видит кусок в chunks и запускает загрузку).
        {
            let keep_from = idx.saturating_sub(KEEP_BEHIND);
            let keep_to = idx + AHEAD + 4;
            let mut s = shared.0.lock().unwrap();
            s.chunks.retain(|k, _| *k >= keep_from && *k <= keep_to);
        }
    }
    let _ = crate::config::log(format!("YouTube stream: соединение закрыто ({reason}), отдано {} байт", pos - start));
}

/// Поднимает локальный сервер для файла `url` размера `size` (0 — размер выясняется запросом).
#[allow(dead_code)]
pub fn serve(url: &str, size: u64) -> Result<VideoServer, String> {
    serve_with(url, size, None)
}

/// То же, но с получением свежего URL по 403 от googlevideo (ссылка протухла при воспроизведении).
pub fn serve_with(url: &str, size: u64, refresh: Option<Refresh>) -> Result<VideoServer, String> {
    let total = if size > 0 { size } else { probe_size(url) };
    if total == 0 {
        return Err("YouTube видео: не удалось узнать размер видеофайла".into());
    }
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("YouTube видео: локальный сервер ({e})"))?;
    let port = listener.local_addr().map_err(|e| format!("YouTube видео: адрес сервера ({e})"))?.port();
    let _ = crate::config::log(format!("YouTube stream: сервер 127.0.0.1:{port}, размер {total} байт"));
    listener.set_nonblocking(true).map_err(|e| format!("YouTube видео: сервер ({e})"))?;
    let shared: Shared = Arc::new((Mutex::new(State { chunks: HashMap::new(), inflight: HashSet::new(), fails: HashMap::new(), stop: false }), Condvar::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let sh2 = shared.clone();
    let st2 = stop.clone();
    let url_arc = Arc::new(Mutex::new(url.to_string()));
    let gate = Arc::new(Mutex::new(()));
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
                    let rf = refresh.clone();
                    let gt = gate.clone();
                    let _ = thread::Builder::new().name("yt-http-conn".into()).spawn(move || {
                        handle_conn(stream, sh, u, total, st, rf, gt);
                    });
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(25)),
                Err(_) => break,
            }
        })
        .map_err(|e| format!("YouTube видео: поток сервера ({e})"))?;
    Ok(VideoServer { port, shared, stop })
}
