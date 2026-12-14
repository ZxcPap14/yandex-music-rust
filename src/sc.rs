//! SoundCloud без официального API: client_id со страницы, поиск через api-v2,
//! звук — progressive-файл либо склейка HLS-сегментов (fMP4) в памяти.
//!
//! Провайдер в РФ режет только `soundcloud.com` и `i1.sndcdn.com`; `api-v2`, мобильный
//! сайт и хранилище аудио открыты, поэтому прокси не нужен.

use crate::api::{Named, Res, Search, Track};
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                  (KHTML, like Gecko) Chrome/124.0 Safari/537.36";
const API: &str = "https://api-v2.soundcloud.com";
/// Обложки у SoundCloud живут на i1.sndcdn.com, а он закрыт; i2..i4 отвечают нормально.
const COVER_HOST: &str = "i2.sndcdn.com";
const CID_TTL: Duration = Duration::from_secs(3600);
/// Кусков в полёте: каждый — отдельное соединение, DPI больше десяти штук не любит.
const PARALLEL: usize = 12;
/// Куски сегмента: больше этого DPI не пропускает (см. `fetch_part`).
const CHUNK: u64 = 16 << 10;
/// Сегментов может быть много (часовой диджей-сет) — столько мегабайт в память не берём.
const LIMIT: usize = 96 << 20;

fn http() -> &'static reqwest::blocking::Client {
    static C: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            // Короткоживущие соединения: DPI рвёт долгоживущие (проверено на Node, curl с чистым
            // соединением на каждый кусок качает всегда).
            .pool_max_idle_per_host(0)
            .user_agent(UA)
            .build()
            .expect("клиент SoundCloud")
    })
}

fn find_after(hay: &str, needle: &str) -> Option<String> {
    let rest = &hay[hay.find(needle)? + needle.len()..];
    Some(rest[..rest.find('"')?].to_string())
}

/// client_id меняется раз в месяцы, но живёт он в разметке мобильной версии сайта.
fn client_id() -> Res<String> {
    static CACHE: OnceLock<Mutex<Option<(String, Instant)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Some((id, at)) = cache.lock().unwrap().clone() {
        if at.elapsed() < CID_TTL {
            return Ok(id);
        }
    }
    let html = http()
        .get("https://m.soundcloud.com/")
        .send()
        .and_then(|r| r.text())
        .map_err(|e| format!("SoundCloud недоступен: {e}"))?;
    let id = find_after(&html, "\"clientId\":\"").ok_or("SoundCloud: не нашёл client_id в странице")?;
    *cache.lock().unwrap() = Some((id.clone(), Instant::now()));
    Ok(id)
}

fn api_get(path: &str, params: &[(&str, &str)]) -> Res<Value> {
    let cid = client_id()?;
    let mut query: Vec<(&str, &str)> = params.to_vec();
    query.push(("client_id", &cid));
    http()
        .get(format!("{API}{path}"))
        .query(&query)
        .send()
        .and_then(|r| r.text())
        .map_err(|e| format!("SoundCloud: {e}"))?
        .parse::<Value>()
        .map_err(|e| format!("SoundCloud: непонятный ответ ({e})"))
}

/// `i1` → `i2`. Размер оставляем `-large`: файл крупнее ~16 КБ DPI тоже режет.
fn cover_uri(url: &str) -> String {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
        .replacen("i1.sndcdn.com", COVER_HOST, 1)
}

fn track_from(t: &Value) -> Option<Track> {
    if t["policy"].as_str() == Some("BLOCK") {
        return None;
    }
    let id = t["id"].as_i64()?;
    let user = &t["user"];
    let name = user["username"].as_str().unwrap_or_default().to_string();
    let artist_id = user["id"].as_i64().map(|n| n.to_string()).unwrap_or_else(|| id.to_string());
    Some(Track {
        queue_index: None,
        revisiting: false,
        playlist_slot: None,
        user_requested: false,
        catalog_only: false,
        id: format!("sc:{id}"),
        album_id: None,
        title: t["title"].as_str().unwrap_or_default().to_string(),
        version: String::new(),
        artists: name.clone(),
        artist_list: vec![Named { id: format!("sc:{artist_id}"), name }],
        duration_ms: t["full_duration"].as_u64().or_else(|| t["duration"].as_u64()).unwrap_or(0),
        cover: t["artwork_url"].as_str().or_else(|| user["avatar_url"].as_str()).map(cover_uri),
        wave_cutout: None,
        explicit: false,
        lyrics: false,
        color: None,
        album_title: String::new(),
        year: None,
        position: None,
        batch_id: String::new(),
    })
}

pub fn search(text: &str) -> Res<Search> {
    let v = api_get("/search/tracks", &[("q", text), ("limit", "50"), ("app_locale", "ru")])?;
    let tracks = v["collection"].as_array().map(|a| a.iter().filter_map(track_from).collect()).unwrap_or_default();
    Ok(Search { tracks, ..Default::default() })
}

/// `id` — без префикса `sc:`.
pub fn track_audio(id: &str) -> Res<Vec<u8>> {
    let v = api_get(&format!("/tracks/{id}"), &[])?;
    let auth = v["track_authorization"].as_str().unwrap_or_default();
    let list = v["media"]["transcodings"].as_array().ok_or("SoundCloud: трек закрыт по региону или удалён")?;
    let progressive = list.iter().find(|t| t["format"]["protocol"].as_str() == Some("progressive"));
    match progressive.or_else(|| list.first()) {
        Some(t) if t["format"]["protocol"].as_str() == Some("progressive") => {
            let url = resolve(t, auth)?;
            fetch(&url)
        }
        Some(t) => hls(t, auth),
        None => Err("SoundCloud: нет доступных транскодингов".into()),
    }
}

/// Транскодинг отдаёт не файл, а JSON `{"url": "..."}` — по нему и лежит звук.
fn resolve(t: &Value, auth: &str) -> Res<String> {
    let url = with_auth(t["url"].as_str().ok_or("SoundCloud: нет ссылки на трек")?, auth)?;
    let body = fetch(&url)?;
    let text = String::from_utf8_lossy(&body);
    find_after(&text, "\"url\":\"").map(|u| u.replace("\\/", "/")).ok_or_else(|| "SoundCloud: не удалось получить ссылку на поток".into())
}

/// Ссылку ломает `client_id`, а иногда ещё и `track_authorization`.
fn with_auth(url: &str, auth: &str) -> Res<String> {
    let sep = if url.contains('?') { '&' } else { '?' };
    let mut full = format!("{url}{sep}client_id={}", client_id()?);
    if !auth.is_empty() {
        full.push_str("&track_authorization=");
        full.push_str(auth);
    }
    Ok(full)
}

/// Любую ссылку SoundCloud тянем кусками: и плейлист, и init-сегмент, и сами куски.
fn fetch(url: &str) -> Res<Vec<u8>> {
    let urls = [url.to_string()];
    fetch_segments(&urls)?.pop().ok_or_else(|| "SoundCloud: пустой ответ".to_string())
}

/// Сплошного файла у SoundCloud обычно нет: отдаётся HLS из fMP4 — init-сегмент плюс куски.
fn hls(t: &Value, auth: &str) -> Res<Vec<u8>> {
    let manifest = resolve(t, auth)?;
    let body = fetch(&manifest)?;
    let body = String::from_utf8_lossy(&body);
    let mut init: Option<String> = None;
    let mut segments: Vec<String> = Vec::new();
    for line in body.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:URI=\"") {
            init = rest.split('"').next().map(str::to_string);
        } else if line.starts_with("https://") {
            segments.push(line.to_string());
        }
    }
    if segments.is_empty() {
        return Err("SoundCloud: плейлист без сегментов".into());
    }
    let mut out = match init {
        Some(init) => fetch(&init)?,
        None => Vec::new(),
    };
    for chunk in fetch_segments(&segments)? {
        if out.len() + chunk.len() > LIMIT {
            return Err("SoundCloud: трек слишком длинный для буфера".into());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Полный размер файла из заголовка `Content-Range: bytes 0-16383/122679`.
fn total_of(content_range: &str) -> Option<u64> {
    content_range.rsplit('/').next()?.trim().parse().ok()
}

/// shortcut: DPI (ТСПУ) глушит ответ этого хоста длиннее ~16 КБ — заголовки приходят, тело
/// стоит. Поэтому сегмент тянем кусками по 16 КБ независимыми запросами; перейти на обычную
/// загрузку, когда провайдер перестанет это делать.
fn fetch_part(url: &str, from: u64, to: u64) -> Res<(Vec<u8>, Option<u64>)> {
    let resp = http()
        .get(url)
        .header(reqwest::header::RANGE, format!("bytes={from}-{to}"))
        .send()
        .map_err(|e| format!("SoundCloud: {e}"))?
        .error_for_status()
        .map_err(|e| format!("SoundCloud: {e}"))?;
    let total = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(total_of);
    let bytes = resp.bytes().map(|b| b.to_vec()).map_err(|e| format!("SoundCloud: {e}"))?;
    Ok((bytes, total))
}

fn retry<T>(mut f: impl FnMut() -> Res<T>) -> Res<T> {
    let mut last = String::new();
    for attempt in 0..3 {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => {
                last = e;
                std::thread::sleep(Duration::from_millis(150 * (attempt + 1) as u64));
            }
        }
    }
    Err(last)
}

/// Задачи качаются параллельно: по одному куску трек собирался бы минутами.
fn parallel_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> Res<R> + Sync) -> Res<Vec<R>> {
    let next = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<R>>> = items.iter().map(|_| Mutex::new(None)).collect();
    let error: Mutex<Option<String>> = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..PARALLEL.min(items.len()).max(1) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= items.len() || error.lock().unwrap().is_some() {
                    break;
                }
                match retry(|| f(&items[i])) {
                    Ok(v) => *slots[i].lock().unwrap() = Some(v),
                    Err(e) => *error.lock().unwrap() = Some(e),
                }
            });
        }
    });
    if let Some(e) = error.into_inner().unwrap() {
        return Err(e);
    }
    slots
        .into_iter()
        .map(|slot| slot.into_inner().unwrap().ok_or_else(|| "SoundCloud: потерялся кусок".to_string()))
        .collect()
}

/// Сегменты одним заходом: сначала по первому куску узнаём размеры, потом докачиваем остальное.
fn fetch_segments(urls: &[String]) -> Res<Vec<Vec<u8>>> {
    let heads = parallel_map(urls, |u| fetch_part(u, 0, CHUNK - 1))?;
    let mut tasks: Vec<(usize, u64, u64)> = Vec::new();
    for (i, (_, total)) in heads.iter().enumerate() {
        let total = total.unwrap_or(0);
        let mut from = CHUNK;
        while from < total {
            tasks.push((i, from, (from + CHUNK - 1).min(total - 1)));
            from += CHUNK;
        }
    }
    let parts = parallel_map(&tasks, |&(i, from, to)| fetch_part(&urls[i], from, to))?;
    let mut out: Vec<Vec<u8>> = heads.into_iter().map(|(data, _)| data).collect();
    for ((i, _, _), (data, _)) in tasks.iter().zip(parts) {
        out[*i].extend_from_slice(&data);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_id_is_taken_from_page() {
        let html = r#"x"hydratable":"apiClient","data":{"id":"ABC123"}y"#;
        assert_eq!(find_after(html, "\"clientId\":\""), None);
        assert_eq!(find_after(r#"{"clientId":"ZZZ","x":1}"#, "\"clientId\":\""), Some("ZZZ".into()));
    }

    #[test]
    fn covers_move_off_the_blocked_host() {
        assert_eq!(
            cover_uri("https://i1.sndcdn.com/artworks-ab-large.jpg"),
            "i2.sndcdn.com/artworks-ab-large.jpg"
        );
    }

    #[test]
    fn transcoding_url_is_read_from_json() {
        let text = r#"{"url":"https:\/\/cf-media.sndcdn.com\/a.mp3?x=1"}"#;
        assert_eq!(
            find_after(text, "\"url\":\"").map(|u| u.replace("\\/", "/")),
            Some("https://cf-media.sndcdn.com/a.mp3?x=1".into())
        );
    }

    #[test]
    fn content_range_gives_the_total_size() {
        assert_eq!(total_of("bytes 0-16383/122679"), Some(122679));
        assert_eq!(total_of("bytes 0-100/*"), None);
    }

    #[test]
    fn blocked_tracks_are_skipped() {
        let v: Value = serde_json::from_str(
            r#"{"id":1,"policy":"BLOCK","title":"t","user":{"username":"u","id":2}}"#,
        )
        .unwrap();
        assert!(track_from(&v).is_none());
        let v: Value = serde_json::from_str(
            r#"{"id":1,"title":"t","duration":1000,"user":{"username":"u","id":2},"artwork_url":null}"#,
        )
        .unwrap();
        let t = track_from(&v).expect("трек");
        assert_eq!(t.id, "sc:1");
        assert_eq!(t.artists, "u");
        assert_eq!(t.duration_ms, 1000);
    }
}
