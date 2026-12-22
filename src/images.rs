//! Обложки: загрузка и декодирование в фоне, кэш в UI-потоке с бюджетом по байтам.
//! Очередь FIFO: обложки приходят в том порядке, в каком запрошены (сверху вниз по списку).

use crate::config::log;
use reqwest::blocking::Client;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

/// Бюджет кэша и размер, до которого он ужимается после ухода со страницы.
/// В лёгком режиме вдвое меньше: обложки чаще качаются заново, зато памяти меньше.
const BUDGET: [usize; 2] = [16 << 20, 8 << 20];
const TRIMMED: [usize; 2] = [10 << 20, 4 << 20];
const WORKERS: usize = 8;

/// (адрес, размер, можно отменить при уходе со страницы)
type Queue = Arc<(Mutex<VecDeque<(String, u32, bool)>>, Condvar)>;
type Waiter = Box<dyn FnOnce(&Image)>;

struct Entry {
    image: Image,
    bytes: usize,
    tick: u64,
}

#[derive(Default)]
struct Inner {
    cache: HashMap<String, Entry>,
    bytes: usize,
    tick: u64,
    waiting: HashMap<String, Vec<Waiter>>,
}

#[derive(Clone)]
pub struct Images {
    inner: Rc<RefCell<Inner>>,
    queue: Queue,
    lite: Rc<Cell<bool>>,
}

thread_local! {
    static CURRENT: RefCell<Option<Images>> = const { RefCell::new(None) };
}

fn decode(bytes: &[u8], px: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let mut img = image::load_from_memory(bytes).ok()?.to_rgba8();
    if img.width() > px || img.height() > px {
        let (w, h) = if img.width() >= img.height() {
            (px, (px as u64 * img.height() as u64 / img.width() as u64).max(1) as u32)
        } else {
            ((px as u64 * img.width() as u64 / img.height() as u64).max(1) as u32, px)
        };
        img = image::imageops::resize(&img, w, h, image::imageops::FilterType::CatmullRom);
    }
    Some(SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height()))
}

/// SoundCloud CDN: i1 заблокирован, i2..i4 работают; провайдер рвёт соединение после 16 КБ,
/// поэтому большие обложки тянем Range-частями по 16 КБ, хост на каждый запрос — по кругу.
const SC_CHUNK: u64 = 16 * 1024;
const SC_TIMEOUT: Duration = Duration::from_millis(2500);

fn sc_part(http: &Client, rest: &str, from: u64, to: u64, start: usize) -> Result<(Vec<u8>, Option<u64>), String> {
    let mut last = String::new();
    for k in 0..3 {
        let host = ["i2", "i3", "i4"][(start + k) % 3];
        let target = format!("https://{host}.sndcdn.com/{rest}");
        match http
            .get(&target)
            .header(reqwest::header::RANGE, format!("bytes={from}-{to}"))
            .timeout(SC_TIMEOUT)
            .send()
            .and_then(|r| r.error_for_status())
            .map_err(|e| crate::config::chain(&e))
        {
            Ok(resp) => {
                let total = resp
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|cr| cr.rsplit('/').next())
                    .and_then(|t| t.trim().parse::<u64>().ok());
                match resp.bytes() {
                    Ok(b) => return Ok((b.to_vec(), total)),
                    Err(e) => last = crate::config::chain(&e),
                }
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn ytimg_client() -> Client {
    static C: std::sync::OnceLock<Mutex<(String, Client)>> = std::sync::OnceLock::new();
    let key = crate::yt::proxy_url().unwrap_or_default();
    let mut g = C
        .get_or_init(|| {
            Mutex::new((
                String::new(),
                Client::builder().timeout(Duration::from_secs(6)).build().expect("http client"),
            ))
        })
        .lock()
        .unwrap();
    if g.0 != key {
        let mut b = Client::builder().timeout(Duration::from_secs(6));
        if !key.is_empty() {
            if let Ok(proxy) = reqwest::Proxy::all(&key) {
                b = b.proxy(proxy);
            }
        }
        if let Ok(c) = b.build() {
            g.1 = c;
            g.0 = key;
        }
    }
    g.1.clone()
}

/// Превью YouTube (`i.ytimg.com/vi/<id>/hqdefault.jpg`) в более высоком качестве под нужный
/// размер: стандартные hqdefault (480x360) для крупной обложки мылят, берём maxresdefault/hq720/
/// sddefault, с откатом на меньшие (maxresdefault есть не у всех роликов).
fn yt_thumb_candidates(src: &str, px: u32) -> Vec<String> {
    let rest = src
        .strip_prefix("https://i.ytimg.com/")
        .or_else(|| src.strip_prefix("http://i.ytimg.com/"))
        .or_else(|| src.strip_prefix("https://img.youtube.com/"))
        .or_else(|| src.strip_prefix("http://img.youtube.com/"));
    let Some(rest) = rest else { return vec![src.to_string()] };
    let Some((dir, file)) = rest.rsplit_once('/') else { return vec![src.to_string()] };
    // Меняем только стандартные имена превью, остальные адреса (webp, кадры) не трогаем.
    let stem = file.split(['?', '.']).next().unwrap_or("");
    if !matches!(stem, "default" | "mqdefault" | "hqdefault" | "sddefault" | "maxresdefault" | "hq720") {
        return vec![src.to_string()];
    }
    let names: &[&str] = if px <= 100 {
        &["mqdefault", "hqdefault", "default"]
    } else if px <= 360 {
        &["sddefault", "hq720", "hqdefault"]
    } else {
        &["maxresdefault", "hq720", "sddefault", "hqdefault"]
    };
    names.iter().map(|n| format!("https://i.ytimg.com/{dir}/{n}.jpg")).collect()
}

fn fetch_sc_image(http: &Client, src: &str, url: &str, px: u32) -> Result<Vec<u8>, String> {
    use std::sync::atomic::AtomicUsize;
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let rest = ["https://i1.sndcdn.com/", "https://i2.sndcdn.com/", "https://i3.sndcdn.com/", "https://i4.sndcdn.com/"]
        .iter()
        .find_map(|p| src.strip_prefix(p));
    let Some(rest) = rest else {
        // Обложки YouTube (i.ytimg.com): сначала напрямую (zapret), если не вышло — резервный прокси.
        let is_yt = src.contains("ytimg.com") || src.contains("googleusercontent.com") || src.contains("ggpht.com");
        let to = if is_yt { Duration::from_secs(6) } else { SC_TIMEOUT };
        let candidates = if src.contains("ytimg.com") || src.contains("youtube.com") {
            yt_thumb_candidates(src, px)
        } else {
            vec![src.to_string()]
        };
        let mut last = String::from("нет вариантов");
        for cand in &candidates {
            let first = http.get(cand).timeout(to).send().and_then(|r| r.error_for_status()).and_then(|r| r.bytes());
            let got = match first {
                Ok(b) => Ok(b),
                Err(e) if is_yt => {
                    log(format!("обложка {url}: напрямую не вышло ({}) — пробую прокси", crate::config::chain(&e)));
                    ytimg_client().get(cand).timeout(to).send().and_then(|r| r.error_for_status()).and_then(|r| r.bytes())
                }
                Err(e) => Err(e),
            };
            match got {
                Ok(b) if !b.is_empty() => return Ok(b.to_vec()),
                Ok(_) => last = "пустой ответ".into(),
                Err(e) => last = crate::config::chain(&e),
            }
            // Сеть/прокси не отвечают — остальные варианты размера тоже не скачаются.
            if last.contains("error sending request") || last.contains("timed out") || last.contains("Connect") {
                break;
            }
        }
        log(format!("обложка {url}: {last}"));
        return Err(last);
    };
    let start = NEXT.fetch_add(1, Ordering::Relaxed) % 3;
    let fail = |msg: String| -> String {
        log(format!("обложка {url}: {msg}"));
        msg
    };
    let (first, total) = sc_part(http, rest, 0, SC_CHUNK - 1, start).map_err(&fail)?;
    let total = total.unwrap_or(first.len() as u64);
    if total > (4 << 20) || first.len() as u64 >= total {
        return Ok(first);
    }
    let mut out = first;
    let mut from = out.len() as u64;
    while from < total {
        let to = (from + SC_CHUNK - 1).min(total - 1);
        let (part, _) = sc_part(http, rest, from, to, start).map_err(&fail)?;
        if part.is_empty() {
            break;
        }
        out.extend_from_slice(&part);
        from += part.len() as u64;
    }
    Ok(out)
}

/// Дисковый кэш сжатых байтов обложек: постоянное хранилище вместо ОЗУ.
/// Ключ — адрес без `#`-суффикса; имя файла — стабильный хэш адреса (две FNV-1a в hex).
/// Бюджет ~64 МБ: при превышении удаляются самые старые по mtime/atime файлы до ~80% лимита.
mod disk {
    use super::*;

    const LIMIT: u64 = 64 << 20;
    const TARGET: u64 = LIMIT * 4 / 5;
    const EXT: &str = "img";

    fn dir() -> PathBuf {
        crate::config::dir().join("cover-cache")
    }

    /// Стабильные (не зависящие от версии компилятора) два 64-битных хэша строки.
    fn hash_pair(s: &str) -> (u64, u64) {
        let mut a: u64 = 0xcbf2_9ce4_8422_2325;
        let mut b: u64 = 0x8422_2325_cbf2_9ce4;
        for &byte in s.as_bytes() {
            a = (a ^ byte as u64).wrapping_mul(0x0000_0100_0000_01b3);
            b = (b ^ (byte as u64).wrapping_mul(0x9e37_79b9)).rotate_left(7).wrapping_mul(0x0000_0100_0000_01b3);
        }
        (a, b)
    }

    fn file_name(key: &str) -> String {
        let (a, b) = hash_pair(key);
        format!("{a:016x}{b:016x}.{EXT}")
    }

    fn path_for(key: &str) -> PathBuf {
        dir().join(file_name(key))
    }

    /// Прочитать сжатые байты с диска; касание mtime, чтобы свежие файлы не удалялись первыми.
    pub(super) fn get(key: &str) -> Option<Vec<u8>> {
        let path = path_for(key);
        let mut f = std::fs::File::open(&path).ok()?;
        let _ = f.set_modified(SystemTime::now());
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut f, &mut bytes).ok()?;
        if bytes.is_empty() {
            return None;
        }
        Some(bytes)
    }

    /// Сохранить байты (атомарно через временный файл) и подчистить переполнение.
    pub(super) fn put(key: &str, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        static LOCK: Mutex<()> = Mutex::new(());
        let dir = dir();
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let name = file_name(key);
        let dest = dir.join(&name);
        let tmp = dir.join(format!("{name}.{}.{}.tmp", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, &dest).is_ok() {
            // готово
        } else {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        prune(&dir);
    }

    /// Удалить самые старые файлы, пока суммарный размер не станет <= TARGET (80% лимита).
    fn prune(dir: &Path) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        let mut total: u64 = 0;
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|x| x.to_str()) != Some(EXT) {
                continue;
            }
            let Ok(md) = entry.metadata() else { continue };
            if !md.is_file() {
                continue;
            }
            let t = md.modified().ok().or_else(|| md.accessed().ok()).unwrap_or(SystemTime::UNIX_EPOCH);
            total = total.saturating_add(md.len());
            files.push((t, md.len(), path));
        }
        if total <= LIMIT {
            return;
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, len, path) in files {
            if total <= TARGET {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    }
}

/// Байты обложки для системного уведомления Android: сначала дисковый кэш, потом сеть.
#[cfg(target_os = "android")]
pub(crate) fn cover_bytes(url: &str, px: u32) -> Option<Vec<u8>> {
    if url.trim().is_empty() {
        return None;
    }
    let src = url.rsplit_once('#').map_or(url, |(u, _)| u);
    if let Some(bytes) = disk::get(src) {
        return Some(bytes);
    }
    let http = crate::http_tls::builder().timeout(Duration::from_secs(20)).build().ok()?;
    let bytes = fetch_sc_image(&http, src, url, px).ok()?;
    disk::put(src, &bytes);
    Some(bytes)
}

fn worker(http: Client, queue: Queue) {
    loop {
        let (url, px) = {
            let (lock, cv) = &*queue;
            let mut q = lock.lock().unwrap();
            while q.is_empty() {
                q = cv.wait(q).unwrap();
            }
            let (url, px, _) = q.pop_front().unwrap();
            (url, px)
        };
        let src = url.rsplit_once('#').map_or(url.as_str(), |(u, _)| u);
        // Промах памяти: сначала дисковый кэш, потом сеть; удачная загрузка оседает на диске.
        let raw = disk::get(src).or_else(|| {
            let b = fetch_sc_image(&http, src, &url, px).ok()?;
            disk::put(src, &b);
            Some(b)
        });
        let buf = raw.and_then(|b| decode(&b, px));
        let _ = slint::invoke_from_event_loop(move || {
            CURRENT.with(|c| {
                if let Some(images) = c.borrow().as_ref() {
                    images.done(url, buf);
                }
            })
        });
    }
}

impl Images {
    pub fn new(lite: bool) -> Images {
        let http = crate::http_tls::builder().timeout(Duration::from_secs(30)).build().expect("http client");
        let queue: Queue = Default::default();
        for i in 0..WORKERS {
            let (http, queue) = (http.clone(), queue.clone());
            std::thread::Builder::new().name(format!("img{i}")).spawn(move || worker(http, queue)).expect("img thread");
        }
        let images = Images { inner: Default::default(), queue, lite: Rc::new(Cell::new(lite)) };
        CURRENT.with(|c| *c.borrow_mut() = Some(images.clone()));
        images
    }

    /// `px` — сторона в физических пикселях. Колбэк вызывается сразу, если картинка уже в кэше.
    pub fn get(&self, url: &str, px: u32, f: impl FnOnce(&Image) + 'static) {
        self.request(url, px, false, f)
    }

    /// То же, но запрос снимается `cancel_pending`, если до него не дошла очередь.
    pub fn get_cancellable(&self, url: &str, px: u32, f: impl FnOnce(&Image) + 'static) {
        self.request(url, px, true, f)
    }

    fn request(&self, url: &str, px: u32, cancellable: bool, f: impl FnOnce(&Image) + 'static) {
        if url.trim_start_matches("https://").is_empty() {
            return;
        }
        // Один адрес в разных размерах — разные записи: картинка декодируется точно под место.
        let key = format!("{url}#{px}");
        let url = key.as_str();
        let mut inner = self.inner.borrow_mut();
        inner.tick += 1;
        let tick = inner.tick;
        if let Some(e) = inner.cache.get_mut(url) {
            e.tick = tick;
            let image = e.image.clone();
            drop(inner);
            f(&image);
            return;
        }
        let first = !inner.waiting.contains_key(url);
        inner.waiting.entry(url.to_string()).or_default().push(Box::new(f));
        drop(inner);
        if first {
            let (lock, cv) = &*self.queue;
            lock.lock().unwrap().push_back((url.to_string(), px, cancellable));
            cv.notify_one();
        }
    }

    /// Убрать из очереди отменяемые запросы, которые ещё не начали качать (ушли со страницы).
    pub fn cancel_pending(&self) {
        let (lock, _) = &*self.queue;
        let mut q = lock.lock().unwrap();
        let dropped: Vec<String> = q.iter().filter(|e| e.2).map(|e| e.0.clone()).collect();
        q.retain(|e| !e.2);
        drop(q);
        let mut inner = self.inner.borrow_mut();
        for u in dropped {
            inner.waiting.remove(&u);
        }
    }

    pub fn clear(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.cache.clear();
        inner.bytes = 0;
    }

    /// Ушли со страницы: выкинуть самые старые обложки сверх `TRIMMED`.
    pub fn trim(&self) {
        let mut inner = self.inner.borrow_mut();
        Self::evict(&mut inner, TRIMMED[self.lite.get() as usize]);
    }

    /// Сменился режим работы: в лёгком кэш сразу ужимается до его бюджета.
    pub fn set_lite(&self, lite: bool) {
        self.lite.set(lite);
        let mut inner = self.inner.borrow_mut();
        Self::evict(&mut inner, BUDGET[lite as usize]);
    }

    fn evict(inner: &mut Inner, limit: usize) {
        while inner.bytes > limit && inner.cache.len() > 1 {
            let oldest = inner.cache.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()).unwrap();
            let e = inner.cache.remove(&oldest).unwrap();
            inner.bytes -= e.bytes;
        }
    }

    fn done(&self, url: String, buf: Option<SharedPixelBuffer<Rgba8Pixel>>) {
        let mut inner = self.inner.borrow_mut();
        let waiters = inner.waiting.remove(&url).unwrap_or_default();
        let Some(buf) = buf else { return };
        let bytes = buf.as_bytes().len();
        let image = Image::from_rgba8(buf);
        inner.tick += 1;
        let tick = inner.tick;
        if let Some(old) = inner.cache.remove(&url) {
            inner.bytes = inner.bytes.saturating_sub(old.bytes);
        }
        inner.bytes += bytes;
        inner.cache.insert(url, Entry { image: image.clone(), bytes, tick });
        Self::evict(&mut inner, BUDGET[self.lite.get() as usize]);
        drop(inner);
        for w in waiters {
            w(&image);
        }
    }
}
