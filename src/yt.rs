//! YouTube Music: поиск через yt-dlp и стрим аудио через googlevideo.
//! Трафик идёт напрямую (DPI обходит zapret); локальный прокси Hiddify
//! (http://127.0.0.1:12334) — только резерв, если прямой запрос не удался. Видео-режим декодирует
//! ffmpeg (см. gui/yt_video.rs); здесь только метаданные и аудиопоток.

use crate::api::{Named, Res, Track};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Резервный прокси (Hiddify), используется только если прямой запрос не удался.
/// Основной путь — напрямую, DPI обходит zapret.
pub const PROXY: &str = "http://127.0.0.1:12334";

fn ytdlp() -> String {
    let p = r"C:\Users\zxcPap14\AppData\Local\Programs\Python\Python312\Scripts\yt-dlp.exe";
    if std::path::Path::new(p).exists() { p.to_string() } else { "yt-dlp".to_string() }
}

pub fn ffmpeg() -> String {
    let p = r"C:\ffmpeg\bin\ffmpeg.exe";
    if std::path::Path::new(p).exists() { p.to_string() } else { "ffmpeg".to_string() }
}

fn command(program: &str, args: &[&str]) -> Result<std::process::Output, String> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stderr(Stdio::piped()).stdout(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.output().map_err(|e| format!("YouTube: не удалось запустить {program} ({e})"))
}

/// yt-dlp напрямую; если не вышло — повтор через PROXY.
fn run_ytdlp(args: &[&str]) -> Result<std::process::Output, String> {
    let out = command(&ytdlp(), args)?;
    if out.status.success() {
        return Ok(out);
    }
    let mut proxied: Vec<&str> = vec!["--proxy", PROXY];
    proxied.extend_from_slice(args);
    let retry = command(&ytdlp(), &proxied)?;
    if retry.status.success() { Ok(retry) } else { Ok(out) }
}

fn client() -> Res<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|e| format!("YouTube: клиент — {e}"))
}

fn bare_id(id: &str) -> &str {
    id.strip_prefix("yt:").unwrap_or(id)
}

fn track_from_video(id: &str, title: &str, uploader: &str, channel_id: &str, duration_ms: u64) -> Track {
    Track {
        queue_index: None,
        revisiting: false,
        playlist_slot: None,
        user_requested: false,
        catalog_only: false,
        id: format!("yt:{id}"),
        album_id: None,
        title: title.to_string(),
        version: String::new(),
        artists: uploader.to_string(),
        artist_list: vec![Named { id: channel_id.to_string(), name: uploader.to_string() }],
        duration_ms,
        cover: Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")),
        wave_cutout: None,
        explicit: false,
        lyrics: false,
        color: None,
        album_title: String::new(),
        year: None,
        position: None,
        batch_id: String::new(),
    }
}

/// Поиск через `yt-dlp ytsearchN:запрос` (flat-playlist, быстро).
pub fn search(query: &str, limit: usize) -> Res<Vec<Track>> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let search = format!("ytsearch{}:{q}", limit.clamp(1, 30));
    let out = run_ytdlp(&["--no-warnings", "--flat-playlist", "--dump-json", &search])?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("YouTube: поиск не удался ({})", err.lines().last().unwrap_or("").chars().take(120).collect::<String>()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut tracks = Vec::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let id = v["id"].as_str().unwrap_or_default();
        let title = v["title"].as_str().unwrap_or_default();
        if id.is_empty() || title.is_empty() {
            continue;
        }
        let uploader = v["uploader"].as_str().or_else(|| v["channel"].as_str()).unwrap_or("YouTube");
        let channel_id = v["channel_id"].as_str().unwrap_or_default();
        let duration_ms = v["duration"].as_f64().unwrap_or(0.0).max(0.0) as u64 * 1000;
        tracks.push(track_from_video(id, title, uploader, channel_id, duration_ms));
    }
    Ok(tracks)
}

#[derive(Clone)]
pub struct Info {
    pub audio_url: String,
    /// Прогрессивные (https, не HLS) avc1/mp4 видео-дорожки: (высота, url, размер в байтах),
    /// по возрастанию высоты.
    pub videos: Vec<(u64, String, u64)>,
    pub title: String,
    pub artist: String,
    pub duration_ms: u64,
}

fn info_cache() -> &'static Mutex<HashMap<String, Info>> {
    static C: OnceLock<Mutex<HashMap<String, Info>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Прямые URL аудио (itag 140) и видео (avc1 mp4 <=480p) из `yt-dlp -J`.
pub fn info(id: &str) -> Res<Info> {
    let id = bare_id(id);
    if let Some(v) = info_cache().lock().unwrap().get(id) {
        return Ok(v.clone());
    }
    let url = format!("https://www.youtube.com/watch?v={id}");
    // -4: ссылки googlevideo привязываются к IPv4-адресу клиента (IPv6-маршрут нестабилен).
    let out = run_ytdlp(&["--no-warnings", "-4", "-J", &url])?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("YouTube: не удалось получить трек ({})", err.lines().last().unwrap_or("").chars().take(120).collect::<String>()));
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("YouTube: ответ yt-dlp — {e}"))?;
    let formats = v["formats"].as_array().cloned().unwrap_or_default();
    let has_url = |f: &&Value| f["url"].as_str().is_some_and(|u| !u.is_empty());

    let audio = formats
        .iter()
        .filter(has_url)
        .filter(|f| f["protocol"].as_str() == Some("https"))
        .filter(|f| f["acodec"].as_str().is_some_and(|a| a != "none") && f["vcodec"].as_str().is_some_and(|a| a == "none"))
        .max_by_key(|f| {
            let itag = f["format_id"].as_str().unwrap_or("");
            let ext = f["ext"].as_str().unwrap_or("");
            let score = (if itag == "140" { 30_000 } else { 0 })
                + (if ext == "m4a" { 2_000 } else { 0 })
                + f["abr"].as_f64().unwrap_or(0.0) as i64;
            score
        })
        .or_else(|| formats.iter().filter(has_url).find(|f| f["format_id"].as_str() == Some("140")));
    let Some(audio) = audio else {
        return Err("YouTube: нет аудиоформата (видео недоступно или заблокировано)".into());
    };
    // Видео: только прогрессивные https-дорожки (HLS-манифесты m3u8_native yt-dlp ставит
    // первыми для той же высоты — ffmpeg по ним читал медленно и дёргался).
    let mut videos: Vec<(u64, String, u64)> = formats
        .iter()
        .filter(has_url)
        .filter(|f| {
            f["protocol"].as_str() == Some("https")
                && f["vcodec"].as_str().is_some_and(|c| c.starts_with("avc1"))
                && f["acodec"].as_str().is_some_and(|c| c == "none")
                && f["ext"].as_str() == Some("mp4")
                && f["height"].as_u64().is_some()
        })
        .filter_map(|f| {
            let h = f["height"].as_u64()?;
            let u = f["url"].as_str()?;
            let size = f["filesize"].as_u64().unwrap_or(0);
            Some((h, u.to_string(), size))
        })
        .collect();
    videos.sort_by_key(|(h, _, _)| *h);
    videos.dedup_by_key(|(h, _, _)| *h);
    let info = Info {
        audio_url: audio["url"].as_str().unwrap_or_default().to_string(),
        videos,
        title: v["title"].as_str().unwrap_or_default().to_string(),
        artist: v["uploader"].as_str().or_else(|| v["channel"].as_str()).unwrap_or("YouTube").to_string(),
        duration_ms: v["duration"].as_f64().unwrap_or(0.0).max(0.0) as u64 * 1000,
    };
    let mut cache = info_cache().lock().unwrap();
    if cache.len() > 24 {
        cache.clear();
    }
    cache.insert(id.to_string(), info.clone());
    Ok(info)
}

/// URL и размер видео-дорожки не выше `max_height` (если такой нет — ближайшая большая).
pub fn video_url(id: &str, max_height: u64) -> Res<(String, u64)> {
    let i = info(id)?;
    i.videos
        .iter()
        .rev()
        .find(|(h, _, _)| *h <= max_height)
        .or_else(|| i.videos.first())
        .map(|(_, u, size)| (u.clone(), *size))
        .ok_or_else(|| "YouTube: у трека нет видео-дорожки".into())
}

/// Аудиопоток для плеера: `id` без `yt:`.
pub fn track_stream(id: &str) -> Res<Arc<crate::stream::Buf>> {
    let id = bare_id(id);
    let cache_key = format!("yt_{id}");
    if let Some(data) = crate::sc::load_disk(&cache_key) {
        return Ok(crate::stream::Buf::complete_bytes(data));
    }
    let info = info(id)?;
    let resp = match client()?.get(&info.audio_url).header(reqwest::header::ACCEPT, "*/*").send() {
        Ok(r) if r.status().is_success() => r,
        _ => reqwest::blocking::Client::builder()
            .proxy(reqwest::Proxy::all(PROXY).map_err(|e| format!("YouTube: прокси - {e}"))?)
            .timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|e| format!("YouTube: клиент - {e}"))?
            .get(&info.audio_url)
            .header(reqwest::header::ACCEPT, "*/*")
            .send()
            .map_err(|e| format!("YouTube: поток недоступен ({e})"))?,
    };
    if !resp.status().is_success() {
        return Err(format!("YouTube: поток вернул {}", resp.status().as_u16()));
    }
    let buf = crate::stream::Buf::download(resp, None).map_err(|e| format!("YouTube: буфер — {e}"))?;
    buf.hide_seekable();
    // Докачанный трек кладём на диск (фоном, через читателя копии буфера).
    let save_id = cache_key.clone();
    let weak_buf = buf.clone();
    std::thread::spawn(move || {
        let mut r = weak_buf.reader();
        let mut all = Vec::new();
        if r.read_to_end(&mut all).is_ok() && !all.is_empty() {
            crate::sc::save_disk(&save_id, &all);
        }
    });
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_id_helpers() {
        assert_eq!(bare_id("yt:abc123"), "abc123");
        assert_eq!(bare_id("abc123"), "abc123");
    }
}
