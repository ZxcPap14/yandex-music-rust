//! YouTube Music: поиск через yt-dlp и стрим аудио через googlevideo.
//! Трафик идёт напрямую (DPI обходит zapret); локальный прокси Hiddify
//! (http://127.0.0.1:12334) — только резерв, если прямой запрос не удался. Видео-режим декодирует
//! ffmpeg (см. gui/yt_video.rs); здесь только метаданные и аудиопоток.

use crate::api::{Named, Res, Track};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Вход в YouTube Music: куки Google/YouTube, добытые из Chrome, и ник аккаунта.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct YtAuth {
    /// Пары name=value (домены google.com/youtube.com).
    pub cookies: Vec<(String, String)>,
    pub sapisid: String,
    #[serde(default)]
    pub name: String,
}

impl YtAuth {
    fn cookie_header(&self) -> String {
        self.cookies.iter().map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join("; ")
    }

    /// `SAPISIDHASH <ts>_<sha1(ts + " " + SAPISID + " https://music.youtube.com")>`.
    fn auth_header(&self) -> String {
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let input = format!("{ts} {} https://music.youtube.com", self.sapisid);
        format!("SAPISIDHASH {ts}_{}", sha1_hex(input.as_bytes()))
    }
}

/// SHA-1 (hex): нужен для SAPISIDHASH; отдельная зависимость ради 20 строк не нужна.
fn sha1_hex(data: &[u8]) -> String {
    let mut h: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, b) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5a827999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

pub fn logged_in() -> bool {
    crate::sc::yt_auth().is_some_and(|a| !a.sapisid.is_empty())
}

pub fn stored_name() -> String {
    crate::sc::yt_auth().map(|a| a.name).unwrap_or_default()
}

/// Локальный резервный прокси (Hiddify), используется в режиме «Авто», если он запущен.
pub const LOCAL_PROXY: &str = "http://127.0.0.1:12334";

struct Connection {
    mode: String,
    proxy: String,
}

fn connection() -> &'static Mutex<Connection> {
    static CONN: OnceLock<Mutex<Connection>> = OnceLock::new();
    CONN.get_or_init(|| {
        Mutex::new(Connection { mode: "auto".into(), proxy: LOCAL_PROXY.into() })
    })
}

/// Настройка подключения YouTube Music: auto / direct / proxy и адрес прокси.
pub fn set_connection(mode: &str, proxy: &str) {
    let mode = match mode.trim() {
        "direct" => "direct",
        "proxy" => "proxy",
        _ => "auto",
    };
    let proxy = match proxy.trim() {
        "" => LOCAL_PROXY.to_string(),
        p if p.contains("://") => p.to_string(),
        p => format!("http://{p}"),
    };
    if let Ok(mut conn) = connection().lock() {
        *conn = Connection { mode: mode.into(), proxy };
    }
}

fn local_proxy_available() -> bool {
    static CACHE: Mutex<Option<(std::time::Instant, bool)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap();
    if let Some((at, ok)) = *cache {
        if at.elapsed() < Duration::from_secs(30) {
            return ok;
        }
    }
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 12334));
    let ok = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok();
    *cache = Some((std::time::Instant::now(), ok));
    ok
}

/// Адрес прокси, если он должен использоваться в текущем режиме.
pub fn proxy_url() -> Option<String> {
    let conn = connection().lock().ok()?;
    match conn.mode.as_str() {
        "direct" => None,
        "proxy" => Some(conn.proxy.clone()),
        _ => local_proxy_available().then(|| LOCAL_PROXY.to_string()),
    }
}

pub fn forced_proxy() -> bool {
    connection().lock().map(|c| c.mode == "proxy").unwrap_or(false)
}

fn ytdlp() -> std::path::PathBuf {
    crate::tools::ytdlp()
}

pub fn ffmpeg() -> std::path::PathBuf {
    crate::tools::ffmpeg()
}

fn command(program: &std::path::Path, args: &[&str]) -> Result<std::process::Output, String> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stderr(Stdio::piped()).stdout(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.output().map_err(|e| format!("YouTube: не удалось запустить {} ({e})", program.display()))
}

/// yt-dlp: в режиме «прокси» — только через прокси; в «авто» — напрямую, при неудаче через прокси.
fn run_ytdlp(args: &[&str]) -> Result<std::process::Output, String> {
    if !crate::tools::installed() {
        return Err("YouTube Music: утилиты не установлены. Откройте «Настройки YouTube Music» и нажмите «Установить с GitHub».".into());
    }
    let program = ytdlp();
    // Меньше внутренних ретраев yt-dlp: медленный первый путь не должен висеть десятки секунд.
    let base = ["--socket-timeout", "8", "--retries", "1", "--fragment-retries", "1"];
    let proxy = proxy_url();
    if forced_proxy() {
        let Some(p) = proxy else { return Err("YouTube: прокси не настроен".into()) };
        let mut proxied: Vec<&str> = vec!["--proxy", p.as_str()];
        proxied.extend_from_slice(&base);
        proxied.extend_from_slice(args);
        return command(&program, &proxied);
    }
    let mut direct: Vec<&str> = base.to_vec();
    direct.extend_from_slice(args);
    let out = command(&program, &direct)?;
    if out.status.success() {
        return Ok(out);
    }
    let Some(p) = proxy else { return Ok(out) };
    let _ = crate::config::log(format!(
        "YouTube: yt-dlp напрямую не сработал ({}), повтор через прокси",
        String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("").chars().take(120).collect::<String>()
    ));
    let mut proxied: Vec<&str> = vec!["--proxy", p.as_str()];
    proxied.extend_from_slice(&base);
    proxied.extend_from_slice(args);
    let retry = command(&program, &proxied)?;
    if retry.status.success() { Ok(retry) } else { Ok(out) }
}

/// Прямой клиент к googlevideo. На Windows он ходит через системный Schannel
/// (`use_native_tls`): rustls-рукопожатие к googlevideo на сетях с DPI/zapret
/// часто рвётся или висит, а Schannel (как у curl.exe) проходит стабильно.
pub fn direct_client(_url: &str, connect_timeout: Duration, timeout: Duration) -> Res<reqwest::blocking::Client> {
    let mut b = reqwest::blocking::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(timeout)
        .pool_max_idle_per_host(0);
    #[cfg(windows)]
    {
        b = b.use_native_tls();
    }
    b.build().map_err(|e| format!("YouTube: клиент — {e}"))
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

/// Поиск по каталогу YouTube Music. Сначала innertube `search` с фильтром «песни»:
/// в строках есть исполнители со ссылками на каналы (yt-dlp flat-playlist их не отдаёт).
/// Если innertube не ответил — запасной путь через yt-dlp.
pub fn search(query: &str, limit: usize) -> Res<Vec<Track>> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let limit = limit.clamp(1, 30);
    if let Ok(v) = innertube("search", serde_json::json!({ "query": q, "params": "EgWKAQIIAWoKEAkQBRAKEAMQBA==" })) {
        let mut tracks: Vec<Track> = Vec::new();
        walk_json(&v, &mut |node| {
            if tracks.len() >= limit {
                return;
            }
            let Some(r) = node.get("musicResponsiveListItemRenderer") else { return };
            let Some(t) = track_from_row(r) else { return };
            if !tracks.iter().any(|x| x.id == t.id) {
                tracks.push(t);
            }
        });
        if !tracks.is_empty() {
            return Ok(tracks);
        }
    }
    search_ytdlp(q, limit)
}

/// Запасной поиск: `music.youtube.com/search`, flat-playlist через yt-dlp.
fn search_ytdlp(q: &str, limit: usize) -> Res<Vec<Track>> {
    let encoded: String = q
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    let url = format!("https://music.youtube.com/search?q={encoded}");
    let out = run_ytdlp(&["--no-warnings", "-4", "--flat-playlist", "--dump-json", &url])?;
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
        // В выдаче music.youtube.com кроме треков есть миксы/плейлисты/артисты (YoutubeTab).
        if id.is_empty() || title.is_empty() || id.len() != 11 || v["ie_key"].as_str() != Some("Youtube") {
            continue;
        }
        let uploader = v["uploader"].as_str().or_else(|| v["channel"].as_str()).unwrap_or("YouTube Music");
        let channel_id = v["channel_id"].as_str().unwrap_or_default();
        let duration_ms = v["duration"].as_f64().unwrap_or(0.0).max(0.0) as u64 * 1000;
        tracks.push(track_from_video(id, title, uploader, channel_id, duration_ms));
        if tracks.len() >= limit.clamp(1, 30) {
            break;
        }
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
    pub channel_id: String,
    pub duration_ms: u64,
    /// URL субтитров YouTube (json3): ручные, иначе автоматические (ASR).
    pub captions: Option<String>,
    /// Когда получены ссылки: googlevideo-URL живут ~6 часов, потом дают 403.
    at: std::time::Instant,
}

/// Сколько считаем ссылки из `Info` свежими (с запасом до истечения на googlevideo).
const URL_TTL: Duration = Duration::from_secs(4 * 3600);

fn info_cache() -> &'static Mutex<HashMap<String, Info>> {
    static C: OnceLock<Mutex<HashMap<String, Info>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Прямые URL аудио (itag 140) и видео (avc1 mp4 <=480p). На десктопе — из `yt-dlp -J`,
/// на Android — InnerTube `player` клиентом ANDROID_VR (yt-dlp/ffmpeg там нет).
pub fn info(id: &str) -> Res<Info> {
    let id = bare_id(id);
    if let Some(v) = info_cache().lock().unwrap().get(id) {
        if v.at.elapsed() < URL_TTL {
            return Ok(v.clone());
        }
    }
    #[cfg(not(target_os = "android"))]
    let info = info_ytdlp(id)?;
    #[cfg(target_os = "android")]
    let info = info_innertube(id)?;
    let mut cache = info_cache().lock().unwrap();
    if cache.len() > 24 {
        cache.clear();
    }
    cache.insert(id.to_string(), info.clone());
    Ok(info)
}

#[cfg(not(target_os = "android"))]
fn info_ytdlp(id: &str) -> Res<Info> {
    let url = format!("https://music.youtube.com/watch?v={id}");
    let started = std::time::Instant::now();
    // -4: ссылки googlevideo привязываются к IPv4-адресу клиента (IPv6-маршрут нестабилен).
    let out = run_ytdlp(&["--no-warnings", "-4", "-J", &url])?;
    let _ = crate::config::log(format!("YouTube: {id} — yt-dlp инфо {} мс", started.elapsed().as_millis()));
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
    let raw_artist = v["artist"]
        .as_str()
        .or_else(|| v["uploader"].as_str())
        .or_else(|| v["channel"].as_str())
        .unwrap_or("YouTube");
    let artist = raw_artist.strip_suffix(" - Topic").unwrap_or(raw_artist).trim().to_string();
    let info = Info {
        audio_url: audio["url"].as_str().unwrap_or_default().to_string(),
        videos,
        title: v["title"].as_str().unwrap_or_default().to_string(),
        artist,
        channel_id: v["channel_id"].as_str().unwrap_or_default().to_string(),
        duration_ms: v["duration"].as_f64().unwrap_or(0.0).max(0.0) as u64 * 1000,
        captions: caption_url(&v),
        at: std::time::Instant::now(),
    };
    Ok(info)
}

/// Android: InnerTube `player` клиентом ANDROID_VR — отдаёт прямые googlevideo-URL
/// без signatureCipher; берём itag 140 (AAC в MP4 — его декодирует symphonia).
#[cfg(target_os = "android")]
fn info_innertube(id: &str) -> Res<Info> {
    const UA: &str = "com.google.android.apps.youtube.vr.oculus/1.60.19 (Linux; U; Android 12; en_US; Quest 3 Build/SQ3A.220605.009.A1) gzip";
    const VER: &str = "1.60.19";
    let body = serde_json::json!({
        "videoId": id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "context": { "client": {
            "clientName": "ANDROID_VR",
            "clientVersion": VER,
            "androidSdkVersion": 32,
            "osName": "Android",
            "osVersion": "12",
            "deviceMake": "Oculus",
            "deviceModel": "Quest 3",
            "hl": "ru",
            "gl": "RU",
            "userLanguage": "ru",
            "userAgent": UA
        }}
    });
    let send = |proxy: Option<&str>| -> Res<Value> {
        let mut b = crate::http_tls::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .pool_max_idle_per_host(0);
        if let Some(p) = proxy {
            b = b.proxy(reqwest::Proxy::all(p).map_err(|e| format!("YouTube: прокси — {e}"))?);
        }
        let cli = b.build().map_err(|e| format!("YouTube: клиент — {e}"))?;
        let r = cli
            .post("https://www.youtube.com/youtubei/v1/player?prettyPrint=false")
            .header("Content-Type", "application/json")
            .header("User-Agent", UA)
            .header("X-YouTube-Client-Name", "28")
            .header("X-YouTube-Client-Version", VER)
            .json(&body)
            .send()
            .map_err(|e| format!("YouTube: сеть — {}", e.without_url()))?;
        if !r.status().is_success() {
            return Err(format!("YouTube: HTTP {}", r.status().as_u16()));
        }
        r.json::<Value>().map_err(|e| format!("YouTube: ответ — {}", e.without_url()))
    };
    let started = std::time::Instant::now();
    let proxy_url = proxy_url();
    let (v, via) = if forced_proxy() {
        let Some(p) = proxy_url.as_deref() else { return Err("YouTube: прокси не настроен".into()) };
        (send(Some(p))?, "прокси")
    } else {
        match send(None) {
            Ok(v) => (v, "напрямую"),
            Err(_) => match proxy_url.as_deref() {
                Some(p) => (send(Some(p))?, "прокси"),
                None => return Err(send(None).err().unwrap_or_else(|| "YouTube: сеть".into())),
            },
        }
    };
    let _ = crate::config::log(format!("YouTube: {id} — InnerTube инфо {} мс ({via})", started.elapsed().as_millis()));
    let status = v["playabilityStatus"]["status"].as_str().unwrap_or("");
    if status != "OK" {
        let reason = v["playabilityStatus"]["reason"].as_str().unwrap_or("трек недоступен");
        return Err(format!("YouTube: {reason}"));
    }
    let formats = v["streamingData"]["adaptiveFormats"].as_array().cloned().unwrap_or_default();
    let audio = formats
        .iter()
        .filter(|f| f["url"].as_str().is_some_and(|u| !u.is_empty()))
        .filter(|f| f["mimeType"].as_str().is_some_and(|m| m.starts_with("audio/mp4")))
        .max_by_key(|f| {
            let itag = f["itag"].as_u64().unwrap_or(0);
            (if itag == 140 { 30_000u64 } else { 0 }) + f["bitrate"].as_u64().unwrap_or(0)
        });
    let Some(audio) = audio else {
        return Err("YouTube: нет аудиоформата (видео недоступно или заблокировано)".into());
    };
    let mut videos: Vec<(u64, String, u64)> = formats
        .iter()
        .filter(|f| {
            f["url"].as_str().is_some()
                && f["mimeType"].as_str().is_some_and(|m| m.starts_with("video/mp4") && m.contains("avc1"))
        })
        .filter_map(|f| {
            let h = f["height"].as_u64()?;
            let u = f["url"].as_str()?;
            let size = f["contentLength"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
            Some((h, u.to_string(), size))
        })
        .collect();
    videos.sort_by_key(|(h, _, _)| *h);
    videos.dedup_by_key(|(h, _, _)| *h);
    let details = &v["videoDetails"];
    let raw_artist = details["author"].as_str().unwrap_or("YouTube");
    let artist = raw_artist.strip_suffix(" - Topic").unwrap_or(raw_artist).trim().to_string();
    let captions = v["captions"]["playerCaptionsTracklistRenderer"]["captionTracks"]
        .as_array()
        .and_then(|list| {
            let pick = |want_ru: bool| {
                list.iter().find(|c| {
                    let lang = c["languageCode"].as_str().unwrap_or("").to_ascii_lowercase();
                    if want_ru {
                        lang == "ru" || lang.starts_with("ru-")
                    } else {
                        lang == "en" || lang.starts_with("en-")
                    }
                })
            };
            let track = pick(true).or_else(|| pick(false)).or_else(|| list.first())?;
            let base = track["baseUrl"].as_str()?;
            Some(if base.contains("fmt=") { base.to_string() } else { format!("{base}&fmt=json3") })
        });
    Ok(Info {
        audio_url: audio["url"].as_str().unwrap_or_default().to_string(),
        videos,
        title: details["title"].as_str().unwrap_or_default().to_string(),
        artist,
        channel_id: details["channelId"].as_str().unwrap_or_default().to_string(),
        duration_ms: details["lengthSeconds"].as_str().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0).max(0.0) as u64 * 1000,
        captions,
        at: std::time::Instant::now(),
    })
}

/// URL субтитров из ответа yt-dlp: ручные, иначе автоматические (ASR), формат json3.
/// Язык: русский, затем английский, затем первый доступный.
#[cfg(not(target_os = "android"))]
fn caption_url(v: &Value) -> Option<String> {
    let pick = |map: &Value| -> Option<String> {
        let obj = map.as_object()?;
        let lang = ["ru", "en"]
            .iter()
            .find_map(|want| {
                obj.keys().find(|k| {
                    let low = k.to_ascii_lowercase();
                    low == **want || low.starts_with(&format!("{want}-"))
                })
            })
            .or_else(|| obj.keys().next())?;
        let list = obj.get(lang)?.as_array()?;
        let u = list.iter().find(|c| c["ext"].as_str() == Some("json3"))?["url"].as_str()?;
        (!u.is_empty()).then(|| u.to_string())
    };
    pick(&v["subtitles"]).or_else(|| pick(&v["automatic_captions"]))
}

/// Текст из субтитров YouTube, когда LRCLIB ничего не нашёл: сначала готовые субтитры,
/// иначе автоматические (ASR). Ссылка на них уже есть в `Info` после запуска yt-dlp.
pub fn caption_lyrics(id: &str) -> Option<crate::api::Lyrics> {
    let id = bare_id(id);
    let url = info(id).ok()?.captions?;
    let started = std::time::Instant::now();
    let body = get_text(&url)?;
    let synced = parse_caption_json3(&body);
    let _ = crate::config::log(format!(
        "YouTube: {id} — субтитры: {} строк, {} байт, {} мс",
        synced.len(),
        body.len(),
        started.elapsed().as_millis()
    ));
    if synced.is_empty() {
        return None;
    }
    Some(crate::api::Lyrics { synced, source: "YouTube".into(), ..Default::default() })
}

fn get_text(url: &str) -> Option<String> {
    let fetch = |cli: reqwest::blocking::Client| -> Option<String> {
        let r = cli.get(url).header(reqwest::header::ACCEPT, "*/*").send().ok()?.error_for_status().ok()?;
        let mut body = String::new();
        r.take(4 * 1024 * 1024).read_to_string(&mut body).ok()?;
        (!body.is_empty()).then_some(body)
    };
    if !forced_proxy() {
        let direct = crate::http_tls::builder()
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(0)
            .build()
            .ok()?;
        if let Some(b) = fetch(direct) {
            return Some(b);
        }
    }
    let proxy_url = proxy_url()?;
    let proxy = crate::http_tls::builder()
        .proxy(reqwest::Proxy::all(&proxy_url).ok()?)
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(10))
        .pool_max_idle_per_host(0)
        .build()
        .ok()?;
    fetch(proxy)
}

fn parse_caption_json3(body: &str) -> Vec<crate::api::SyncLine> {
    let v: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let Some(events) = v["events"].as_array() else { return Vec::new() };
    let mut out: Vec<crate::api::SyncLine> = Vec::new();
    for e in events {
        let Some(segs) = e["segs"].as_array() else { continue };
        let mut text = String::new();
        for s in segs {
            if let Some(t) = s["utf8"].as_str() {
                text.push_str(t);
            }
        }
        let text = text.replace(['\r', '\n'], " ").trim().to_string();
        if text.is_empty() || out.last().is_some_and(|l| l.text == text) {
            continue;
        }
        let Some(from) = e["tStartMs"].as_f64() else { continue };
        let from = (from / 1000.0) as f32;
        let to = e["dDurationMs"].as_f64().filter(|d| *d > 0.0).map(|d| from + (d / 1000.0) as f32);
        out.push(crate::api::SyncLine { from, to, text });
    }
    // Авто-субтитры перекрываются по времени: строку держим до следующей (как в LRC).
    for i in 0..out.len().saturating_sub(1) {
        let next = out[i + 1].from;
        out[i].to = Some(next);
    }
    out
}

/// Длительность из уже загруженного `info()` (без запуска yt-dlp), мс; 0 — если ещё не знаем.
pub fn cached_duration_ms(id: &str) -> u64 {
    info_cache().lock().unwrap().get(bare_id(id)).map(|i| i.duration_ms).unwrap_or(0)
}

/// Настоящий автор и канал из уже полученных метаданных (для подстановки в историю/лайки).
pub fn cached_artist(id: &str) -> Option<(String, String)> {
    let cache = info_cache().lock().unwrap();
    let i = cache.get(bare_id(id))?;
    if i.channel_id.is_empty() || i.artist.is_empty() || i.artist == "YouTube" {
        return None;
    }
    Some((i.channel_id.clone(), i.artist.clone()))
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

/// Сбросить кэш метаданных и получить свежую ссылку на видео (после 403 от googlevideo).
pub fn video_url_refresh(id: &str, max_height: u64) -> Res<(String, u64)> {
    info_cache().lock().unwrap().remove(bare_id(id));
    video_url(id, max_height)
}

/// Открыть аудиопоток по прямой ссылке: в «авто» напрямую, при неудаче через прокси;
/// в режиме «прокси» — только через прокси.
/// `Some(код)` в ошибке — googlevideo ответил HTTP-ошибкой (403 = ссылка протухла).
fn open_audio(url: &str, from: Option<u64>) -> Result<(reqwest::blocking::Response, &'static str), (Option<u16>, String)> {
    let with_range = |rb: reqwest::blocking::RequestBuilder| match from {
        Some(n) => rb.header(reqwest::header::RANGE, format!("bytes={n}-")),
        None => rb,
    };
    let started = std::time::Instant::now();
    let mut direct_err: (Option<u16>, String) = (None, "YouTube: поток недоступен".into());
    if !forced_proxy() {
        // Прямые попытки: соединение с googlevideo на части сетей рвётся сразу, но вторая-третья
        // попытка проходит; прокси (если он есть) — только после них.
        for attempt in 0..3u32 {
            let res = match direct_client(url, Duration::from_secs(4), Duration::from_secs(12)) {
                Ok(c) => with_range(c.get(url).header(reqwest::header::ACCEPT, "*/*"))
                    .send()
                    .map_err(|e| (None, format!("{}", e.without_url()))),
                Err(e) => Err((None, e)),
            };
            match res {
                Ok(r) if r.status().is_success() => {
                    if started.elapsed() > Duration::from_millis(1200) {
                        let _ = crate::config::log(format!("YouTube: аудио напрямую за {} мс", started.elapsed().as_millis()));
                    }
                    return Ok((r, "напрямую"));
                }
                Ok(r) => {
                    let status = r.status().as_u16();
                    direct_err = (Some(status), format!("YouTube: поток вернул {status}"));
                    // 403/404 — ссылка протухла, повторять её бессмысленно.
                    if status == 403 || status == 404 {
                        break;
                    }
                }
                Err(e) => direct_err = e,
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(300 + 300 * attempt as u64));
            }
        }
        let _ = crate::config::log(format!(
            "YouTube: аудио напрямую за {} мс — {}",
            started.elapsed().as_millis(),
            direct_err.1
        ));
    }
    let Some(proxy_url) = proxy_url() else {
        return Err(direct_err);
    };
    let t1 = std::time::Instant::now();
    let cli = crate::http_tls::builder()
        .proxy(reqwest::Proxy::all(&proxy_url).map_err(|e| (None, format!("YouTube: прокси - {e}")))?)
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(12))
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|e| (None, format!("YouTube: клиент - {e}")))?;
    let proxied = with_range(cli.get(url).header(reqwest::header::ACCEPT, "*/*")).send();
    match proxied {
        Ok(r) if r.status().is_success() => {
            let _ = crate::config::log(format!("YouTube: аудио через прокси за {} мс", t1.elapsed().as_millis()));
            Ok((r, "прокси"))
        }
        Ok(r) => Err((Some(r.status().as_u16()), format!("YouTube: поток вернул {}", r.status().as_u16()))),
        Err(e) => {
            let msg = format!("YouTube: поток недоступен ({})", e.without_url());
            let _ = crate::config::log(format!("YouTube: аудио через прокси за {} мс — {msg}", t1.elapsed().as_millis()));
            // Сеть/прокси не ответили: если напрямую был явный HTTP-код (403), он важнее.
            match direct_err {
                (Some(code), m) if code == 403 => Err((Some(code), m)),
                _ => Err((None, msg)),
            }
        }
    }
}

/// Свежая ссылка на аудио и открытый поток; при 403 один раз перезапрашивает ссылку.
fn open_audio_url(id: &str, from: Option<u64>) -> Result<(reqwest::blocking::Response, &'static str), (Option<u16>, String)> {
    // 403 от googlevideo = ссылка протухла/не принята: один раз быстро берём свежую через yt-dlp.
    let mut attempt = 0u32;
    loop {
        let meta = info(id).map_err(|e| (None, e))?;
        match open_audio(&meta.audio_url, from) {
            Ok(x) => return Ok(x),
            Err((Some(403), _)) if attempt < 1 => {
                attempt += 1;
                let _ = crate::config::log(format!("YouTube: {id} — 403, повторное получение ссылки, попытка {attempt}"));
                info_cache().lock().unwrap().remove(id);
            }
            Err(e) => return Err(e),
        }
    }
}

/// Качает аудио в буфер с докачкой: при обрыве берёт свежую ссылку и продолжает
/// с того же байта (Range), чтобы перемотка в конец и обрывы сети не роняли трек.
fn audio_stream(id: String, first: reqwest::blocking::Response, total: Option<u64>) -> std::io::Result<Arc<crate::stream::Buf>> {
    let buf = crate::stream::Buf::streaming(total)?;
    let b = buf.clone();
    std::thread::spawn(move || {
        let mut resp = Some(first);
        let mut received: u64 = 0;
        let mut skip: u64 = 0;
        let mut fails: u32 = 0;
        let mut resume_at: u64 = 0;
        loop {
            let mut r = match resp.take() {
                Some(r) => r,
                None => {
                    fails += 1;
                    if fails > 4 {
                        b.fail("YouTube: поток оборвался".into());
                        return;
                    }
                    let _ = crate::config::log(format!("YouTube: {id} — докачка с {received} байт, попытка {fails}"));
                    std::thread::sleep(Duration::from_millis((60 + 80 * fails as u64).min(300)));
                    info_cache().lock().unwrap().remove(&id);
                    match open_audio_url(&id, (received > 0).then_some(received)) {
                        Ok((r, _)) => {
                            // Сервер может проигнорировать Range и отдать файл с начала.
                            skip = if received > 0 && r.status().as_u16() != 206 { received } else { 0 };
                            resume_at = received;
                            r
                        }
                        Err((_, e)) => {
                            b.fail(e);
                            return;
                        }
                    }
                }
            };
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                match std::io::Read::read(&mut r, &mut chunk) {
                    Ok(0) => {
                        if total.is_none() {
                            b.finish();
                            return;
                        }
                        break;
                    }
                    Ok(n) => {
                        let mut data = &chunk[..n];
                        if skip > 0 {
                            let cut = (skip as usize).min(data.len());
                            skip -= cut as u64;
                            data = &data[cut..];
                        }
                        if !data.is_empty() {
                            if let Err(e) = b.push(data) {
                                b.fail(format!("YouTube: буфер — {e}"));
                                return;
                            }
                            received += data.len() as u64;
                            // Сбрасываем счётчик обрывов только после заметного прогресса,
                            // иначе прокси, отдающий по паре байт и рвущий связь, крутит цикл вечно.
                            if received >= resume_at + 64 * 1024 {
                                fails = 0;
                                resume_at = received;
                            }
                        }
                        if total.is_some_and(|t| received >= t) {
                            b.finish();
                            return;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = crate::config::log(format!("YouTube: {id} — обрыв на {received} байт: {e}"));
                        break;
                    }
                }
            }
        }
    });
    Ok(buf)
}

/// Аудиопоток для плеера: `id` без `yt:`.
pub fn track_stream(id: &str) -> Res<Arc<crate::stream::Buf>> {
    let id = bare_id(id);
    let cache_key = format!("yt_{id}");
    if let Some(data) = crate::sc::load_disk(&cache_key) {
        return Ok(crate::stream::Buf::complete_bytes(data));
    }
    let started = std::time::Instant::now();
    let (resp, via) = open_audio_url(id, None).map_err(|(_, e)| e)?;
    let _ = crate::config::log(format!(
        "YouTube: {id} — поток открыт за {} мс ({via})",
        started.elapsed().as_millis()
    ));
    let total = resp.content_length();
    let saveable = total.is_some();
    let buf = audio_stream(id.to_string(), resp, total).map_err(|e| format!("YouTube: буфер — {e}"))?;
    // Докачанный трек кладём на диск (фоном, через читателя копии буфера).
    let save_id = cache_key.clone();
    let weak_buf = buf.clone();
    std::thread::spawn(move || {
        let mut r = weak_buf.reader();
        let mut all = Vec::new();
        if saveable && r.read_to_end(&mut all).is_ok() && !all.is_empty() {
            crate::sc::save_disk(&save_id, &all);
        }
    });
    Ok(buf)
}

fn vtext(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(s) = v.get("simpleText").and_then(|x| x.as_str()) {
        return s.to_string();
    }
    if let Some(runs) = v.get("runs").and_then(|r| r.as_array()) {
        return runs.iter().filter_map(|r| r.get("text").and_then(|t| t.as_str())).collect::<Vec<_>>().join("");
    }
    String::new()
}

fn deep_text(v: &Value) -> String {
    let direct = vtext(v);
    if !direct.is_empty() {
        return direct;
    }
    if let Some(a) = v.as_array() {
        for x in a {
            let t = deep_text(x);
            if !t.is_empty() {
                return t;
            }
        }
    }
    if let Some(o) = v.as_object() {
        for x in o.values() {
            let t = deep_text(x);
            if !t.is_empty() {
                return t;
            }
        }
    }
    String::new()
}

/// Текст колонки списка. Ключи serde_json::Value отсортированы, поэтому обход
/// `deep_text` по колонке цепляет `displayPriority` раньше `text` — берём text напрямую.
fn col_text(c: &Value) -> String {
    for key in ["musicResponsiveListItemFlexColumnRenderer", "musicResponsiveListItemFixedColumnRenderer"] {
        if let Some(t) = c.get(key).and_then(|r| r.get("text")) {
            let s = vtext(t);
            if !s.is_empty() {
                return s;
            }
        }
    }
    deep_text(c)
}

fn walk_json<'a>(v: &'a Value, f: &mut impl FnMut(&'a Value)) {
    f(v);
    if let Some(a) = v.as_array() {
        for x in a {
            walk_json(x, f);
        }
    } else if let Some(o) = v.as_object() {
        for x in o.values() {
            walk_json(x, f);
        }
    }
}

fn pick_thumbnail(v: &Value) -> String {
    let mut best: (u64, String) = (0, String::new());
    walk_json(v, &mut |node| {
        if let Some(ts) = node.get("thumbnails").and_then(|t| t.as_array()) {
            if let Some(t) = ts.last() {
                let w = t.get("width").and_then(|w| w.as_u64()).unwrap_or(0);
                let u = t.get("url").and_then(|u| u.as_str()).unwrap_or("");
                if !u.is_empty() && w >= best.0 {
                    best = (w, u.to_string());
                }
            }
        }
    });
    best.1
}

/// Длительность из подписи/таймкода: «3:45», «1:02:03» или «3 минуты 5 секунд».
fn parse_duration_text(s: &str) -> u64 {
    let t = s.trim();
    if !t.is_empty() && t.contains(':') && t.chars().all(|c| c.is_ascii_digit() || c == ':') {
        let mut ms = 0u64;
        for part in t.split(':') {
            if let Ok(n) = part.parse::<u64>() {
                ms = ms * 60 + n;
            }
        }
        return ms * 1000;
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut digits = false;
    for c in t.chars() {
        if c.is_ascii_digit() {
            if !digits && !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            digits = true;
            cur.push(c);
        } else if c.is_alphabetic() {
            if digits && !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            digits = false;
            cur.extend(c.to_lowercase());
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
            digits = false;
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    let (mut h, mut m, mut sec) = (0u64, 0u64, 0u64);
    let mut i = 0;
    while i + 1 < tokens.len() {
        if let Ok(n) = tokens[i].parse::<u64>() {
            let unit = &tokens[i + 1];
            if unit.starts_with("час") {
                h = n;
                i += 2;
                continue;
            } else if unit.starts_with("мин") {
                m = n;
                i += 2;
                continue;
            } else if unit.starts_with("сек") {
                sec = n;
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    (h * 3600 + m * 60 + sec) * 1000
}

fn innertube(endpoint: &str, body: Value) -> Res<Value> {
    let auth = crate::sc::yt_auth();
    innertube_with(endpoint, body, auth.as_ref())
}

fn innertube_with(endpoint: &str, body: Value, auth: Option<&YtAuth>) -> Res<Value> {
    let mut payload = body;
    if let Some(o) = payload.as_object_mut() {
        o.insert(
            "context".into(),
            serde_json::json!({ "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": "1.20241202.01.00",
                "hl": "ru",
                "gl": "RU",
                "userLanguage": "ru"
            }}),
        );
    }
    let send = |client: &reqwest::blocking::Client| -> Result<Value, String> {
        let mut req = client
            .post(format!("https://music.youtube.com/youtubei/v1/{endpoint}?prettyPrint=false"))
            .header("Content-Type", "application/json")
            .header("X-YouTube-Client-Name", "67")
            .header("X-YouTube-Client-Version", "1.20241202.01.00");
        if let Some(a) = auth {
            req = req
                .header("Cookie", a.cookie_header())
                .header("Authorization", a.auth_header())
                .header("X-Goog-AuthUser", "0")
                .header("Origin", "https://music.youtube.com");
        }
        let r = req
            .json(&payload)
            .timeout(Duration::from_secs(12))
            .send()
            .map_err(|e| format!("YouTube Music /{endpoint}: {}", e.without_url()))?;
        if !r.status().is_success() {
            let code = r.status().as_u16();
            let body = r.text().unwrap_or_default();
            let body = body.chars().take(180).collect::<String>();
            return Err(format!("YouTube Music /{endpoint}: HTTP {code}{}", if body.is_empty() { String::new() } else { format!(" — {body}") }));
        }
        r.json::<Value>().map_err(|e| format!("YouTube Music /{endpoint}: ответ — {}", e.without_url()))
    };
    let client = |proxy: Option<&str>| -> Result<reqwest::blocking::Client, String> {
        let mut b = crate::http_tls::builder()
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(12))
            .pool_max_idle_per_host(0);
        if let Some(p) = proxy {
            b = b.proxy(reqwest::Proxy::all(p).map_err(|e| format!("YouTube Music: прокси — {e}"))?);
        }
        b.build().map_err(|e| format!("YouTube Music: клиент — {e}"))
    };
    let proxy_url = proxy_url();
    if forced_proxy() {
        let Some(p) = proxy_url.as_deref() else { return Err("YouTube Music: прокси не настроен".into()) };
        let cli = client(Some(p))?;
        let mut last = String::new();
        for attempt in 0..2u32 {
            match send(&cli) {
                Ok(v) => return Ok(v),
                Err(e) => last = e,
            }
            if attempt == 0 {
                std::thread::sleep(Duration::from_millis(300));
            }
        }
        return Err(last);
    }
    let direct = client(None).map_err(|e| format!("YouTube Music: клиент — {e}"))?;
    let mut last = String::new();
    for attempt in 0..2u32 {
        match send(&direct) {
            Ok(v) => return Ok(v),
            Err(e) => last = e,
        }
        if attempt == 0 {
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    if let Some(p) = proxy_url.as_deref() {
        let _ = crate::config::log(format!("YouTube Music /{endpoint}: напрямую не вышло ({last}), пробую прокси"));
        if let Ok(cli) = client(Some(p)) {
            if let Ok(v) = send(&cli) {
                return Ok(v);
            }
        }
    }
    Err(last)
}

/// Явный флаг `logged_in` из ответа YouTube: `Some(false)` — точно не вошёл, `None` — поля нет.
fn logged_in_flag(v: &Value) -> Option<bool> {
    let mut flag = None;
    walk_json(v, &mut |node| {
        if flag.is_none() && node.get("key").and_then(|k| k.as_str()) == Some("logged_in") {
            flag = Some(node.get("value").and_then(|x| x.as_str()) == Some("1"));
        }
    });
    flag
}

fn account_name_of(v: &Value) -> String {
    let mut name = String::new();
    walk_json(v, &mut |node| {
        if !name.is_empty() {
            return;
        }
        if let Some(h) = node.get("activeAccountHeaderRenderer") {
            let n = vtext(h.get("accountName").unwrap_or(&Value::Null));
            let e = vtext(h.get("email").unwrap_or(&Value::Null));
            if !n.is_empty() {
                name = n;
            } else if !e.is_empty() {
                name = e;
            }
        } else if let Some(n) = node.get("accountName") {
            let t = vtext(n);
            if !t.is_empty() {
                name = t;
            }
        }
    });
    name
}

/// Проверить куки: запрос `account/account_menu` с этой авторизацией.
pub fn verify_auth(auth: &YtAuth) -> Res<String> {
    let v = innertube_with("account/account_menu", serde_json::json!({}), Some(auth))?;
    if logged_in_flag(&v) != Some(true) {
        return Err(format!("YouTube Music: вход не подтверждён (logged_in={:?})", logged_in_flag(&v)));
    }
    let name = account_name_of(&v);
    Ok(if name.is_empty() { "YouTube Music".into() } else { name })
}

/// Жива ли сохранённая сессия: `Some(false)` — YouTube точно ответил «не вошёл»
/// (куки истекли), `None` — проверить не удалось (сеть/ошибка), не трогаем вход.
pub fn auth_alive(auth: &YtAuth) -> Option<bool> {
    let v = innertube_with("account/account_menu", serde_json::json!({}), Some(auth)).ok()?;
    logged_in_flag(&v)
}

/// Войти через выбранный браузер (отдельный профиль, куки через CDP).
#[cfg(not(target_os = "android"))]
pub fn login(browser: &str) -> Res<String> {
    crate::yt_login::login(browser)
}

#[cfg(target_os = "android")]
pub fn login(_browser: &str) -> Res<String> {
    Err("Вход YouTube Music на Android пока недоступен".into())
}

/// Названия установленных браузеров для выбора при входе.
#[cfg(not(target_os = "android"))]
pub fn browsers() -> Vec<String> {
    crate::yt_login::browsers().into_iter().map(|(n, _, _)| n).collect()
}

#[cfg(target_os = "android")]
pub fn browsers() -> Vec<String> {
    Vec::new()
}

pub fn logout() {
    crate::sc::set_yt_auth(None);
}

/// Лайк/дизлайк на YouTube Music (`like/like` / `like/removelike`). Без входа — no-op:
/// лайки тогда хранятся только локально (в «Мне нравится» без аккаунта).
pub fn set_like(id: &str, liked: bool) -> Res<()> {
    if !logged_in() {
        return Ok(());
    }
    let vid = bare_id(id);
    let endpoint = if liked { "like/like" } else { "like/removelike" };
    innertube(endpoint, serde_json::json!({ "target": { "videoId": vid } }))?;
    Ok(())
}

/// Метаданные «Мне нравится» из аккаунта (browseId `FEmusic_liked_videos`).
/// Если YouTube ответил «не вошёл» — ошибка, а не пустой список: иначе локальные лайки
/// можно принять за устаревшие и стереть.
pub fn liked_tracks() -> Res<Vec<Track>> {
    if !logged_in() {
        return Err("YouTube Music: нет входа".into());
    }
    let v = innertube("browse", serde_json::json!({ "browseId": "FEmusic_liked_videos" }))?;
    if logged_in_flag(&v) == Some(false) {
        return Err("сессия истекла — войдите в аккаунт заново".into());
    }
    Ok(parse_playlist(&v).tracks)
}

/// Карточка подборки/микса/альбома с главной YouTube Music.
#[derive(Clone)]
pub struct YtCard {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub cover: String,
}

fn cards_from(v: &Value) -> Vec<YtCard> {
    let mut out: Vec<YtCard> = Vec::new();
    walk_json(v, &mut |node| {
        let Some(item) = node.get("musicTwoRowItemRenderer") else { return };
        let Some(browse) = item
            .get("navigationEndpoint")
            .and_then(|n| n.get("browseEndpoint"))
            .and_then(|b| b.get("browseId"))
            .and_then(|b| b.as_str())
        else {
            return;
        };
        let title = vtext(item.get("title").unwrap_or(&Value::Null));
        if title.is_empty() || browse.starts_with("UC") || out.iter().any(|c| c.id == browse) {
            return;
        }
        let subtitle = vtext(item.get("subtitle").unwrap_or(&Value::Null));
        let cover = pick_thumbnail(item);
        if cover.is_empty() {
            return;
        }
        out.push(YtCard { id: browse.to_string(), title, subtitle, cover });
    });
    out
}

/// Раздел подборок YouTube Music: заголовок и карточки.
#[derive(Clone)]
pub struct YtSection {
    pub title: String,
    pub cards: Vec<YtCard>,
}

/// Карточки из всех каруселей ответа browse, с заголовками секций.
fn sections_from(v: &Value) -> Vec<YtSection> {
    let mut out: Vec<YtSection> = Vec::new();
    walk_json(v, &mut |node| {
        let Some(shelf) = node.get("musicCarouselShelfRenderer") else { return };
        let title = shelf
            .get("header")
            .and_then(|h| h.get("musicCarouselShelfBasicHeaderRenderer"))
            .and_then(|h| h.get("title"))
            .map(vtext)
            .unwrap_or_default();
        let cards: Vec<YtCard> = cards_from(shelf)
            .into_iter()
            .filter(|c| c.id.starts_with("VL") || c.id.starts_with("MPRE"))
            .collect();
        if cards.is_empty() {
            return;
        }
        let title = if title.is_empty() { "Подборки".to_string() } else { title };
        if out.iter().any(|s| s.title == title) {
            return;
        }
        out.push(YtSection { title, cards });
    });
    out
}

/// Секции главной YouTube Music (`FEmusic_home`; с входом — личные миксы).
pub fn home_sections() -> Res<Vec<YtSection>> {
    let v = innertube("browse", serde_json::json!({ "browseId": "FEmusic_home" }))?;
    Ok(sections_from(&v))
}

/// Новинки (новые альбомы и синглы) из `FEmusic_explore`.
pub fn explore_sections() -> Res<Vec<YtSection>> {
    let v = innertube("browse", serde_json::json!({ "browseId": "FEmusic_explore" }))?;
    Ok(sections_from(&v))
}

/// Чарты (`FEmusic_charts`): хит-парады.
pub fn chart_sections() -> Res<Vec<YtSection>> {
    let v = innertube("browse", serde_json::json!({ "browseId": "FEmusic_charts" }))?;
    Ok(sections_from(&v))
}

/// Подборки по настроениям: берём несколько категорий из «Настроений и жанров»
/// и из каждой — первую карусель с плейлистами.
fn mood_sections() -> Vec<YtSection> {
    let Ok(v) = innertube("browse", serde_json::json!({ "browseId": "FEmusic_moods_and_genres" })) else {
        return Vec::new();
    };
    let mut picks: Vec<String> = Vec::new();
    walk_json(&v, &mut |node| {
        let Some(btn) = node.get("musicNavigationButtonRenderer") else { return };
        let Some(be) = btn.get("clickCommand").and_then(|c| c.get("browseEndpoint")) else { return };
        let id = be.get("browseId").and_then(|x| x.as_str()).unwrap_or("");
        let params = be.get("params").and_then(|x| x.as_str()).unwrap_or("");
        if id == "FEmusic_moods_and_genres_category" && !params.is_empty() && !picks.iter().any(|p| p == params) && picks.len() < 6 {
            picks.push(params.to_string());
        }
    });
    let handles: Vec<_> = picks
        .into_iter()
        .map(|params| {
            std::thread::spawn(move || {
                let v = innertube(
                    "browse",
                    serde_json::json!({ "browseId": "FEmusic_moods_and_genres_category", "params": params }),
                )
                .ok()?;
                sections_from(&v).into_iter().next()
            })
        })
        .collect();
    let mut out = Vec::new();
    for h in handles {
        if let Ok(Some(s)) = h.join() {
            out.push(s);
        }
    }
    out
}

/// Все структурированные подборки для страницы «Миксы и подборки»:
/// библиотека, секции главной, настроения, новинки, чарты (без повторов, до 8 карточек в секции).
pub fn collections() -> Res<Vec<YtSection>> {
    let (lib, home, moods, explore, charts) = std::thread::scope(|sc| {
        let h_lib = sc.spawn(|| if logged_in() { library_lists().unwrap_or_default() } else { Vec::new() });
        let h_home = sc.spawn(|| home_sections().unwrap_or_default());
        let h_moods = sc.spawn(mood_sections);
        let h_explore = sc.spawn(|| explore_sections().unwrap_or_default());
        let h_chart = sc.spawn(|| chart_sections().unwrap_or_default());
        (
            h_lib.join().unwrap_or_default(),
            h_home.join().unwrap_or_default(),
            h_moods.join().unwrap_or_default(),
            h_explore.join().unwrap_or_default(),
            h_chart.join().unwrap_or_default(),
        )
    });
    let mut out: Vec<YtSection> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut add = |title: String, cards: Vec<YtCard>| {
        let fresh: Vec<YtCard> = cards.into_iter().filter(|c| !seen.iter().any(|s| s == &c.id)).take(8).collect();
        if fresh.is_empty() {
            return;
        }
        for c in &fresh {
            seen.push(c.id.clone());
        }
        out.push(YtSection { title, cards: fresh });
    };
    // «Миксы для вас» — первыми, как на music.youtube.com.
    let (mixes, home): (Vec<YtSection>, Vec<YtSection>) = home
        .into_iter()
        .partition(|s| s.title.to_lowercase().contains("микс"));
    for s in mixes {
        add(s.title, s.cards);
    }
    add("Из библиотеки".into(), lib);
    for s in home {
        add(s.title, s.cards);
    }
    for s in moods {
        add(s.title, s.cards);
    }
    for s in explore {
        add(s.title, s.cards);
    }
    for s in charts {
        add(s.title, s.cards);
    }
    if out.is_empty() {
        return Err("YouTube Music: не удалось загрузить подборки".into());
    }
    Ok(out)
}

/// Миксы, плейлисты и альбомы с главной YouTube Music (`FEmusic_home`; с входом — личные).
pub fn home_lists() -> Res<Vec<YtCard>> {
    let v = innertube("browse", serde_json::json!({ "browseId": "FEmusic_home" }))?;
    Ok(cards_from(&v))
}

/// Плейлисты пользователя из библиотеки (`FEmusic_library_landing`).
pub fn library_lists() -> Res<Vec<YtCard>> {
    if !logged_in() {
        return Ok(Vec::new());
    }
    let v = innertube("browse", serde_json::json!({ "browseId": "FEmusic_library_landing" }))?;
    let mut cards = cards_from(&v);
    // VLLM — «Понравившаяся музыка»: без params пустой ответ, а в сайдбаре уже есть «Мне нравится».
    cards.retain(|c| c.id.starts_with("VL") && c.id != "VLLM");
    Ok(cards)
}

/// Плейлисты/альбомы из ответа innertube `search`: только карточки с id `VL…`/`MPRE…`.
fn search_playlist_cards(v: &Value) -> Vec<YtCard> {
    cards_from(v)
        .into_iter()
        .filter(|c| c.id.starts_with("VL") || c.id.starts_with("MPRE"))
        .take(24)
        .collect()
}

fn filter_cards_by_query(cards: Vec<YtCard>, q: &str) -> Vec<YtCard> {
    let needle = q.trim().to_lowercase();
    if needle.is_empty() {
        return cards;
    }
    cards
        .into_iter()
        .filter(|c| c.title.to_lowercase().contains(&needle) || c.subtitle.to_lowercase().contains(&needle))
        .collect()
}

/// Поиск плейлистов/подборок YouTube Music. Сначала innertube `search` (карточки из ответа);
/// если он пуст или не ответил — подборки с главной, отфильтрованные по названию.
/// Ошибкой не падает: в худшем случае вернёт пустой список.
pub fn search_playlists(query: &str) -> Res<Vec<YtCard>> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    if let Ok(v) = innertube("search", serde_json::json!({ "query": q })) {
        let cards = search_playlist_cards(&v);
        if !cards.is_empty() {
            return Ok(cards);
        }
    }
    let own = home_lists().unwrap_or_default();
    Ok(filter_cards_by_query(own, q).into_iter().take(24).collect())
}

pub struct YtList {
    pub title: String,
    pub subtitle: String,
    pub cover: String,
    pub tracks: Vec<Track>,
}

/// Треки микса/плейлиста/альбома YouTube Music по `browseId` (VL…, MPREb_…).
pub fn browse_playlist(browse_id: &str) -> Res<YtList> {
    let v = innertube("browse", serde_json::json!({ "browseId": browse_id }))?;
    let list = parse_playlist(&v);
    if list.tracks.is_empty() {
        return Err("YouTube Music: в подборке нет доступных треков".into());
    }
    Ok(list)
}

/// Исполнители из второй колонки строки списка: до первого « • » (дальше альбом/год/длительность).
/// Каждый run со ссылкой на канал (`browseId` UC…) — отдельный исполнитель для карточки.
fn row_artists(r: &Value) -> (String, Vec<Named>) {
    let text = r
        .get("flexColumns")
        .and_then(|c| c.as_array())
        .and_then(|a| a.get(1))
        .and_then(|c| {
            for key in ["musicResponsiveListItemFlexColumnRenderer", "musicResponsiveListItemFixedColumnRenderer"] {
                if let Some(t) = c.get(key).and_then(|x| x.get("text")) {
                    return Some(t);
                }
            }
            None
        });
    let fallback = || ("YouTube Music".to_string(), vec![Named { id: String::new(), name: "YouTube Music".to_string() }]);
    let Some(text) = text else { return fallback() };
    let Some(runs) = text.get("runs").and_then(|r| r.as_array()) else {
        let raw = vtext(text);
        let name = raw.split(" • ").next().unwrap_or("").trim().to_string();
        if name.is_empty() {
            return fallback();
        }
        return (name.clone(), vec![Named { id: String::new(), name }]);
    };
    let mut raw = String::new();
    let mut list: Vec<Named> = Vec::new();
    for run in runs {
        let txt = run.get("text").and_then(|t| t.as_str()).unwrap_or("");
        if txt.contains('•') {
            break;
        }
        raw.push_str(txt);
        let bid = run
            .get("navigationEndpoint")
            .and_then(|n| n.get("browseEndpoint"))
            .and_then(|b| b.get("browseId"))
            .and_then(|b| b.as_str())
            .unwrap_or("");
        let name = txt.trim();
        if bid.starts_with("UC") && !name.is_empty() && !list.iter().any(|a| a.id == bid) {
            list.push(Named { id: bid.to_string(), name: name.to_string() });
        }
    }
    let name = raw.trim().to_string();
    if name.is_empty() {
        return fallback();
    }
    if list.is_empty() {
        list.push(Named { id: String::new(), name: name.clone() });
    }
    (name, list)
}

/// Длительность строки списка: fixed-колонка, таймкод во второй колонке (« • 2:10»)
/// или подпись кнопки воспроизведения в overlay.
fn row_duration(r: &Value) -> u64 {
    if let Some(fixed) = r.get("fixedColumns").and_then(|c| c.as_array()) {
        for c in fixed {
            let text = col_text(c);
            if text.contains(':') {
                let dur = parse_duration_text(&text);
                if dur > 0 {
                    return dur;
                }
            }
        }
    }
    if let Some(cols) = r.get("flexColumns").and_then(|c| c.as_array()) {
        for c in cols.iter().skip(1) {
            for part in col_text(c).split(" • ") {
                let p = part.trim();
                if p.contains(':') && p.chars().all(|ch| ch.is_ascii_digit() || ch == ':') {
                    let dur = parse_duration_text(p);
                    if dur > 0 {
                        return dur;
                    }
                }
            }
        }
    }
    let label = r
        .get("overlay")
        .and_then(|o| o.get("musicItemThumbnailOverlayRenderer"))
        .and_then(|o| o.get("content"))
        .and_then(|c| c.get("musicPlayButtonRenderer"))
        .and_then(|p| p.get("accessibilityPlayData"))
        .and_then(|a| a.get("accessibilityData"))
        .and_then(|a| a.get("label"))
        .and_then(|l| l.as_str())
        .unwrap_or("");
    parse_duration_text(label)
}

/// Трек из строки списка/поиска YouTube Music (`musicResponsiveListItemRenderer`).
fn track_from_row(r: &Value) -> Option<Track> {
    let vid = r
        .get("playlistItemData")
        .and_then(|p| p.get("videoId"))
        .and_then(|x| x.as_str())
        .or_else(|| {
            r.get("navigationEndpoint")
                .and_then(|n| n.get("watchEndpoint"))
                .and_then(|w| w.get("videoId"))
                .and_then(|x| x.as_str())
        })?;
    if vid.len() != 11 {
        return None;
    }
    let cols = r.get("flexColumns").and_then(|c| c.as_array()).cloned().unwrap_or_default();
    let t = cols.first().map(|c| col_text(c)).unwrap_or_default();
    if t.is_empty() {
        return None;
    }
    let (artist, artist_list) = row_artists(r);
    let dur = row_duration(r);
    let mut tr = track_from_video(vid, &t, &artist, "", dur);
    tr.artist_list = artist_list;
    tr.cover = Some(format!("https://i.ytimg.com/vi/{vid}/hqdefault.jpg"));
    Some(tr)
}

fn parse_playlist(v: &Value) -> YtList {
    let mut title = String::new();
    let mut subtitle = String::new();
    let mut cover = String::new();
    walk_json(&v, &mut |node| {
        if !title.is_empty() {
            return;
        }
        for key in [
            "musicDetailHeaderRenderer",
            "musicResponsiveHeaderRenderer",
            "musicEditablePlaylistDetailHeaderRenderer",
            "musicImmersiveHeaderRenderer",
            "musicVisualHeaderRenderer",
        ] {
            if let Some(h) = node.get(key) {
                let t = vtext(h.get("title").unwrap_or(&Value::Null));
                if !t.is_empty() {
                    title = t;
                    subtitle = vtext(h.get("subtitle").unwrap_or(&Value::Null));
                    if subtitle.is_empty() {
                        // У исполнителя: «6,5 млн слушателей в месяц», иначе первая строка описания.
                        subtitle = vtext(h.get("monthlyListenerCount").unwrap_or(&Value::Null));
                    }
                    if subtitle.is_empty() {
                        let d = vtext(h.get("description").unwrap_or(&Value::Null));
                        subtitle = d.lines().next().unwrap_or("").chars().take(160).collect::<String>();
                    }
                    cover = pick_thumbnail(h);
                    return;
                }
            }
        }
    });
    let mut tracks: Vec<Track> = Vec::new();
    walk_json(&v, &mut |node| {
        if let Some(r) = node.get("musicResponsiveListItemRenderer") {
            let Some(mut tr) = track_from_row(r) else { return };
            if tracks.iter().any(|t| t.id == tr.id) {
                return;
            }
            tr.album_title = title.clone();
            tracks.push(tr);
        }
    });
    if title.is_empty() {
        title = "YouTube Music".into();
    }
    if cover.is_empty() {
        cover = tracks.first().and_then(|t| t.cover.clone()).unwrap_or_default();
    }
    YtList { title, subtitle, cover, tracks }
}

/// Карточка исполнителя YouTube Music по `browseId` канала (`UC…`).
pub fn artist(browse_id: &str) -> Res<YtList> {
    let id = browse_id.trim();
    if id.is_empty() {
        return Err("YouTube Music: не указан исполнитель".into());
    }
    let v = innertube("browse", serde_json::json!({ "browseId": id }))?;
    let list = parse_playlist(&v);
    if list.tracks.is_empty() {
        return Err("YouTube Music: у исполнителя нет доступных треков".into());
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_id_helpers() {
        assert_eq!(bare_id("yt:abc123"), "abc123");
        assert_eq!(bare_id("abc123"), "abc123");
    }

    #[test]
    #[ignore]
    fn live_direct_audio_range() {
        let meta = info("NScsIjBG-g8").expect("info");
        let cli = direct_client(&meta.audio_url, Duration::from_secs(4), Duration::from_secs(12)).expect("client");
        let r = cli
            .get(&meta.audio_url)
            .header(reqwest::header::RANGE, "bytes=0-1023")
            .header(reqwest::header::ACCEPT, "*/*")
            .send()
            .expect("send");
        assert_eq!(r.status().as_u16(), 206);
        assert_eq!(r.bytes().expect("body").len(), 1024);
    }

    #[test]
    fn sha1_known_vector() {
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
    }

    #[test]
    fn caption_url_prefers_manual_then_auto_json3() {
        let manual = serde_json::json!({
            "subtitles": { "en": [{ "ext": "json3", "url": "manual-en" }] },
            "automatic_captions": { "ru": [{ "ext": "json3", "url": "auto-ru" }] }
        });
        assert_eq!(caption_url(&manual).as_deref(), Some("manual-en"));
        let auto = serde_json::json!({
            "subtitles": { "en": [{ "ext": "vtt", "url": "manual-vtt" }] },
            "automatic_captions": {
                "en": [{ "ext": "json3", "url": "auto-en" }],
                "ru": [{ "ext": "json3", "url": "auto-ru" }]
            }
        });
        assert_eq!(caption_url(&auto).as_deref(), Some("auto-ru"));
        assert_eq!(caption_url(&serde_json::json!({})), None);
    }

    #[test]
    fn playlist_search_cards_and_filter() {
        let resp = serde_json::json!({
            "contents": [
                {"musicTwoRowItemRenderer": {
                    "title": {"runs": [{"text": "Плейлист A"}]},
                    "subtitle": {"runs": [{"text": "Автор"}]},
                    "navigationEndpoint": {"browseEndpoint": {"browseId": "VLPL123"}},
                    "thumbnailRenderer": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
                        {"url": "https://img/a.jpg", "width": 120, "height": 120}
                    ]}}}
                }},
                {"musicTwoRowItemRenderer": {
                    "title": {"runs": [{"text": "Канал"}]},
                    "navigationEndpoint": {"browseEndpoint": {"browseId": "UCabc"}},
                    "thumbnailRenderer": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
                        {"url": "https://img/uc.jpg", "width": 120, "height": 120}
                    ]}}}
                }},
                {"musicTwoRowItemRenderer": {
                    "title": {"runs": [{"text": "Альбом B"}]},
                    "subtitle": {"runs": [{"text": "Исполнитель"}]},
                    "navigationEndpoint": {"browseEndpoint": {"browseId": "MPREb_1"}},
                    "thumbnailRenderer": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
                        {"url": "https://img/b.jpg", "width": 120, "height": 120}
                    ]}}}
                }},
                {"musicTwoRowItemRenderer": {
                    "title": {"runs": [{"text": "Плейлист A"}]},
                    "navigationEndpoint": {"browseEndpoint": {"browseId": "VLPL123"}},
                    "thumbnailRenderer": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
                        {"url": "https://img/a.jpg", "width": 120, "height": 120}
                    ]}}}
                }}
            ]
        });
        let cards = search_playlist_cards(&resp);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].id, "VLPL123");
        assert_eq!(cards[0].title, "Плейлист A");
        assert_eq!(cards[1].id, "MPREb_1");
        let card = |id: &str, title: &str, subtitle: &str| YtCard {
            id: id.into(),
            title: title.into(),
            subtitle: subtitle.into(),
            cover: String::new(),
        };
        let all = vec![card("1", "Летний плейс", "Автор"), card("2", "Зимний", "ПЛЕЙС автора"), card("3", "Другое", "")];
        assert_eq!(filter_cards_by_query(all.clone(), "плейс").len(), 2);
        assert_eq!(filter_cards_by_query(all.clone(), "  ").len(), 3);
        assert!(filter_cards_by_query(all, "нет такого").is_empty());
    }

    #[test]
    fn caption_json3_parses_timed_lines() {
        let body = r#"{"events":[
            {"tStartMs":1000,"dDurationMs":2000,"segs":[{"utf8":"Привет "},{"utf8":"мир\n"}]},
            {"tStartMs":1000,"dDurationMs":2000,"segs":[{"utf8":"Привет мир"}]},
            {"tStartMs":3000,"dDurationMs":0,"segs":[{"utf8":"\n"}]},
            {"tStartMs":4000,"segs":[{"utf8":"ещё"}]}
        ]}"#;
        let lines = parse_caption_json3(body);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "Привет мир");
        assert_eq!(lines[0].from, 1.0);
        assert_eq!(lines[0].to, Some(4.0));
        assert_eq!(lines[1].text, "ещё");
        assert_eq!(lines[1].from, 4.0);
        assert_eq!(lines[1].to, None);
    }
}
