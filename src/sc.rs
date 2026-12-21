//! SoundCloud без официального API: client_id со страницы, поиск через api-v2,
//! звук — progressive-файл либо склейка HLS-сегментов (fMP4) в памяти.
//!
//! Провайдер в РФ режет только `soundcloud.com` и `i1.sndcdn.com`; `api-v2`, мобильный
//! сайт и хранилище аудио открыты, поэтому прокси нужен только для скорости (Cloudflare
//! Worker, поле `relay_url` в sc.json).

use crate::api::{Named, Res, Search, Track};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                  (KHTML, like Gecko) Chrome/124.0 Safari/537.36";
const API: &str = "https://api-v2.soundcloud.com";
const AUTHORIZE: &str = "https://secure.soundcloud.com/authorize";
const TOKEN_URL: &str = "https://secure.soundcloud.com/oauth/token";
/// OAuth-клиент веб-входа SoundCloud (из бандла soundcloud.com, `client_id` конфига),
/// его токен принимает api-v2. `cmBYJoe...` — client_id запросов api-web, для OAuth не годится
/// (redirect_uri mismatch). У CLI-клиента из soundcloud/api токен проходит только в api-reg.
const LOGIN_CLIENT_ID: &str = "AIHZZjzO6rIdedSyW65nc3VZfwnq6n8n";
const REDIRECT_URI: &str = "https://soundcloud.com/signin/callback";
/// Обложки у SoundCloud живут на i1.sndcdn.com, а он закрыт; i2..i4 отвечают нормально.
const COVER_HOST: &str = "i2.sndcdn.com";
const CID_TTL: Duration = Duration::from_secs(3600);
/// Параллельных кусков: качаем агрессивно, DPI режет отдельные ответы, а не полосу.
const PARALLEL: usize = 32;
/// Размер куска: больше 22 КБ DPI обрывает на 16 384 Б (см. замеры в SOUNDCLOUD.md).
const CHUNK: u64 = 16 << 10;
/// Сегментов может быть много (часовой сет) — столько мегабайт в память не берём.
const LIMIT: usize = 96 << 20;
/// Сколько последних треков держим в памяти: текущий + следующий предзагруженный.
const AUDIO_CACHE: usize = 3;

fn http() -> &'static reqwest::blocking::Client {
    static C: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    C.get_or_init(|| {
        crate::http_tls::builder()
            .timeout(Duration::from_secs(30))
            // Свежие соединения на каждый кусок: DPI убивает keep-alive после ответа
            // длиннее ~16 КБ (проверено: второй запрос на том же соединении отваливается).
            .pool_max_idle_per_host(0)
            .user_agent(UA)
            .build()
            .expect("клиент SoundCloud")
    })
}

/// Клиент для кусков: обрыв по DPI приходит через ~11 с, поэтому не ждём 30 с, а быстро ретраим.
fn chunk_http() -> &'static reqwest::blocking::Client {
    static C: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    C.get_or_init(|| {
        crate::http_tls::builder()
            .timeout(Duration::from_secs(4))
            .pool_max_idle_per_host(0)
            .user_agent(UA)
            .build()
            .expect("SoundCloud chunk")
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
    let resp = http()
        .get(format!("{API}{path}"))
        .query(&query)
        .send()
        .map_err(|e| format!("SoundCloud: {e}"))?;
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if !status.is_success() {
        return Err(format!("SoundCloud: ошибка {} ({})", status.as_u16(), text.chars().take(120).collect::<String>()));
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    text.parse::<Value>().map_err(|e| format!("SoundCloud: непонятный ответ ({e})"))
}

/// Запрос с OAuth-токеном: только для методов, которым нужен аккаунт.
fn api_auth(method: reqwest::Method, path: &str, params: &[(&str, &str)]) -> Res<Value> {
    let token = fresh_token()?.ok_or("SoundCloud: войдите в аккаунт")?;
    let cid = client_id()?;
    let mut query: Vec<(&str, &str)> = params.to_vec();
    query.push(("client_id", &cid));
    let resp = http()
        .request(method, format!("{API}{path}"))
        .query(&query)
        .header(reqwest::header::AUTHORIZATION, format!("OAuth {token}"))
        .send()
        .map_err(|e| format!("SoundCloud: {e}"))?;
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if !status.is_success() {
        return Err(format!("SoundCloud: ошибка {} ({})", status.as_u16(), text.chars().take(120).collect::<String>()));
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    text.parse::<Value>().map_err(|e| format!("SoundCloud: непонятный ответ ({e})"))
}

// ---------------------------------------------------------------------------
// Сессия, OAuth (PKCE + loopback), настройки в sc.json
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ScSession {
    pub access_token: String,
    pub refresh_token: String,
    /// Unix-время истечения access_token.
    pub expires_at: u64,
    pub user_id: String,
    pub username: String,
    pub avatar: String,
    pub permalink: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ScFile {
    #[serde(default)]
    session: Option<ScSession>,
    #[serde(default)]
    relay_url: String,
    #[serde(default)]
    last_service: i32,
    /// Лайки и история лежат локально: работают и без входа в аккаунт.
    #[serde(default)]
    liked: Vec<ScSavedTrack>,
    #[serde(default)]
    history: Vec<ScSavedTrack>,
    /// Экономия трафика: брать lq-поток (96 kbps) вместо sq (160 kbps).
    #[serde(default)]
    economy: bool,
    /// Качество видео YouTube Music: "360", "480", "720" или "1080" (высота в пикселях).
    #[serde(default = "default_yt_quality")]
    yt_quality: String,
    /// Вход в YouTube Music (куки Google/YouTube, добытые из Chrome).
    #[serde(default)]
    yt_auth: Option<crate::yt::YtAuth>,
    /// Время последнего локального изменения лайка YT (`yt:…` → unix-сек): свежий
    /// лайк/дизлайк не затирается устаревшим ответом «Мне нравится» из аккаунта.
    #[serde(default)]
    like_touched: HashMap<String, u64>,
}

fn default_yt_quality() -> String {
    "1080".into()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SavedArtist {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ScSavedTrack {
    id: String,
    title: String,
    artists: String,
    duration_ms: u64,
    #[serde(default)]
    cover: Option<String>,
    #[serde(default)]
    artist_list: Vec<SavedArtist>,
}

impl ScSavedTrack {
    fn from_track(t: &Track) -> Self {
        Self {
            id: t.id.clone(),
            title: t.title.clone(),
            artists: t.artists.clone(),
            duration_ms: t.duration_ms,
            cover: t.cover.clone(),
            artist_list: t
                .artist_list
                .iter()
                .map(|a| SavedArtist { id: a.id.clone(), name: a.name.clone() })
                .collect(),
        }
    }

    fn to_track(&self) -> Track {
        Track {
            playlist_slot: None,
            user_requested: false,
            id: self.id.clone(),
            album_id: None,
            title: self.title.clone(),
            version: String::new(),
            artists: self.artists.clone(),
            artist_list: self
                .artist_list
                .iter()
                .filter(|a| !a.name.is_empty())
                .map(|a| Named { id: a.id.clone(), name: a.name.clone() })
                .collect(),
            duration_ms: self.duration_ms,
            cover: self.cover.clone(),
            wave_cutout: None,
            explicit: false,
            lyrics: false,
            color: None,
            album_title: String::new(),
            year: None,
            position: None,
            batch_id: String::new(),
            queue_index: None,
            revisiting: false,
            catalog_only: false,
        }
    }
}

pub fn last_service() -> i32 {
    store().lock().unwrap().last_service
}

pub fn set_last_service(service: i32) {
    with_file(|f| f.last_service = service);
}

fn store_path() -> PathBuf {
    crate::config::dir().join("sc.json")
}

fn load_file() -> ScFile {
    std::fs::read_to_string(store_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_file(file: &ScFile) {
    let _ = std::fs::create_dir_all(crate::config::dir());
    if let Ok(text) = serde_json::to_string_pretty(file) {
        let path = store_path();
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
            return;
        }
        let _ = std::fs::remove_file(&tmp);
    }
}

/// shortcut: токены лежат в sc.json открытым текстом — для личного клиента ок;
/// если понадобится защита от других программ под тем же пользователем, перевести на
/// crate::secret::seal.
fn store() -> &'static Mutex<ScFile> {
    static S: OnceLock<Mutex<ScFile>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(load_file()))
}

fn with_file<T>(f: impl FnOnce(&mut ScFile) -> T) -> T {
    let mut guard = store().lock().unwrap();
    let out = f(&mut guard);
    save_file(&guard);
    out
}

pub fn session() -> Option<ScSession> {
    store().lock().unwrap().session.clone()
}

pub fn is_logged_in() -> bool {
    session().is_some_and(|s| !s.access_token.is_empty())
}

fn set_session(session: Option<ScSession>) {
    with_file(|f| f.session = session);
}

pub fn relay_url() -> String {
    store().lock().unwrap().relay_url.clone()
}

pub fn set_relay_url(url: &str) {
    with_file(|f| f.relay_url = url.trim().trim_matches('/').to_string());
    let _ = crate::config::log(format!("SoundCloud: релей = {}", if url.trim().is_empty() { "напрямую" } else { url.trim() }));
}

fn random_b64(bytes: usize) -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut out = Vec::with_capacity(bytes + 16);
    let mut round: u64 = 0;
    while out.len() < bytes {
        // RandomState::new() берёт ключи из ОС; хешируем время/pid, чтобы даже совпадение
        // ключей не давало одинаковый verifier.
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        h.write_u128(nanos);
        h.write_u32(std::process::id());
        h.write_u64(round);
        round += 1;
        out.extend_from_slice(&h.finish().to_le_bytes());
    }
    out.truncate(bytes);
    URL_SAFE_NO_PAD.encode(out)
}

fn pkce_pair() -> (String, String) {
    let verifier = random_b64(32);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn parse_query(query: &str) -> std::collections::HashMap<String, String> {
    fn decode(s: &str) -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'%' if i + 2 < bytes.len() => {
                    if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                    out.push(b'%');
                    i += 1;
                }
                b'+' => {
                    out.push(b' ');
                    i += 1;
                }
                b => {
                    out.push(b);
                    i += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (decode(k), decode(v)))
        .collect()
}

pub(crate) fn open_browser(url: &str) {
    #[cfg(target_os = "windows")]
    let spawned = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();
    #[cfg(target_os = "macos")]
    let spawned = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "android")]
    let spawned: Result<(), std::io::Error> = {
        crate::sys::open_url(url);
        Ok(())
    };
    #[cfg(all(unix, not(any(target_os = "macos", target_os = "android"))))]
    let spawned = std::process::Command::new("xdg-open").arg(url).spawn();
    if let Err(e) = spawned {
        let _ = crate::config::log(format!("SoundCloud: браузер не открылся ({e}), ссылка: {url}"));
    }
}

#[derive(Deserialize)]
struct TokenResp {
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_in: u64,
}

fn token_request(form: &[(&str, &str)]) -> Res<TokenResp> {
    let resp = http()
        .post(TOKEN_URL)
        .header(reqwest::header::ACCEPT, "application/json; charset=utf-8")
        .form(form)
        .send()
        .map_err(|e| format!("SoundCloud: сервер входа недоступен ({e})"))?;
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if !status.is_success() {
        return Err(format!("SoundCloud: вход не удался ({status}): {}", text.chars().take(160).collect::<String>()));
    }
    // Ответ веб-клиента может содержать null в expires_in/refresh_token — берём поля по одному.
    let v: Value = serde_json::from_str(&text)
        .map_err(|e| format!("SoundCloud: непонятный ответ входа ({e}): {}", text.chars().take(160).collect::<String>()))?;
    let access_token = v["access_token"].as_str().unwrap_or_default().to_string();
    if access_token.is_empty() {
        return Err(format!("SoundCloud: в ответе входа нет access_token: {}", text.chars().take(160).collect::<String>()));
    }
    Ok(TokenResp {
        access_token,
        refresh_token: v["refresh_token"].as_str().unwrap_or_default().to_string(),
        // expires_in=null у веб-клиента значит «без срока»: не считаем токен протухшим через час.
        expires_in: v["expires_in"].as_u64().unwrap_or(30 * 24 * 3600),
    })
}

/// `sub` из JWT access_token: `soundcloud:users:1420460331` -> `1420460331`.
fn user_id_from_token(token: &str) -> String {
    let Some(payload) = token.split('.').nth(1) else { return String::new() };
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(payload) else { return String::new() };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { return String::new() };
    v["sub"]
        .as_str()
        .and_then(|s| s.rsplit(':').next())
        .unwrap_or_default()
        .to_string()
}

fn apply_token(session: &mut ScSession, tok: TokenResp) {
    session.access_token = tok.access_token;
    if !tok.refresh_token.is_empty() {
        // refresh_token одноразовый: сохраняем новый, иначе следующий refresh упадёт.
        session.refresh_token = tok.refresh_token;
    }
    session.expires_at = crate::config::now_secs() + tok.expires_in.max(60).saturating_sub(30);
    if session.user_id.is_empty() {
        session.user_id = user_id_from_token(&session.access_token);
    }
}

static REFRESH_LOCK: Mutex<()> = Mutex::new(());

fn refresh_session() -> Res<String> {
    let _guard = REFRESH_LOCK.lock().unwrap();
    let Some(mut s) = session() else { return Err("SoundCloud: войдите в аккаунт".into()) };
    if s.expires_at > crate::config::now_secs() + 20 && !s.access_token.is_empty() {
        return Ok(s.access_token);
    }
    if s.refresh_token.is_empty() {
        return Err("SoundCloud: сессия истекла — войдите в аккаунт заново".into());
    }
    let old_refresh = s.refresh_token.clone();
    let tok = token_request(&[
        ("grant_type", "refresh_token"),
        ("client_id", LOGIN_CLIENT_ID),
        ("refresh_token", &s.refresh_token),
    ])?;
    apply_token(&mut s, tok);
    let token = s.access_token.clone();
    // Пока шёл запрос, пользователь мог выйти или войти заново: не воскрешаем старую сессию.
    let kept = with_file(|f| {
        if f.session.as_ref().is_some_and(|cur| cur.refresh_token == old_refresh) {
            f.session = Some(s);
            true
        } else {
            false
        }
    });
    if !kept {
        return Err("SoundCloud: вход изменился во время обновления - войдите заново".into());
    }
    Ok(token)
}

fn fresh_token() -> Res<Option<String>> {
    let Some(s) = session() else { return Ok(None) };
    if s.expires_at > crate::config::now_secs() + 20 && !s.access_token.is_empty() {
        return Ok(Some(s.access_token));
    }
    refresh_session().map(Some)
}

/// Текст из буфера обмена (Windows; в остальных ОС пусто).
#[cfg(target_os = "windows")]
pub(crate) fn read_clipboard() -> String {
    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(h: isize) -> i32;
        fn GetClipboardData(fmt: u32) -> isize;
        fn CloseClipboard() -> i32;
        fn IsClipboardFormatAvailable(fmt: u32) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalLock(h: isize) -> *const u16;
        fn GlobalUnlock(h: isize) -> i32;
        fn GlobalSize(h: isize) -> usize;
    }
    unsafe {
        if IsClipboardFormatAvailable(13) == 0 || OpenClipboard(0) == 0 {
            return String::new();
        }
        let mut out = String::new();
        let h = GetClipboardData(13);
        if h != 0 {
            let p = GlobalLock(h);
            if !p.is_null() {
                let max = GlobalSize(h) / 2;
                let mut len = 0usize;
                while len < max && *p.add(len) != 0 {
                    len += 1;
                }
                out = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
                GlobalUnlock(h);
            }
        }
        CloseClipboard();
        out
    }
}

#[cfg(target_os = "android")]
pub(crate) fn read_clipboard() -> String {
    crate::sys::read_clipboard()
}

#[cfg(not(any(target_os = "windows", target_os = "android")))]
pub(crate) fn read_clipboard() -> String {
    String::new()
}

/// Незавершённый вход: (verifier, state). Живёт между вызовами, чтобы код из браузера
/// можно было подсунуть и автоматически (буфер обмена), и вручную (вставка ссылки).
static PENDING_LOGIN: Mutex<Option<(String, String)>> = Mutex::new(None);

/// Достаёт `state` и `code` из вставленной callback-ссылки (или из буфера обмена).
fn parse_callback(text: &str) -> Res<(String, String)> {
    let text = text.trim();
    let query = text
        .find('?')
        .map(|q| text[q + 1..].split('#').next().unwrap_or("").to_string())
        .filter(|q| q.contains("code=") && q.contains("state="))
        .ok_or_else(|| "SoundCloud: в ссылке нет code и state — скопируйте весь адрес из браузера (Ctrl+L, Ctrl+C)".to_string())?;
    let params = parse_query(&query);
    let err = params.get("error").cloned().unwrap_or_default();
    if !err.is_empty() {
        let msg = params.get("error_description").cloned().unwrap_or_else(|| err.clone());
        return Err(format!("SoundCloud: вход отклонён — {err}: {msg}"));
    }
    let state = params.get("state").cloned().unwrap_or_default();
    let code = params.get("code").cloned().unwrap_or_default();
    if state.is_empty() || code.is_empty() {
        return Err("SoundCloud: в ссылке нет code или state".into());
    }
    Ok((state, code))
}

/// Обменивает `code` из callback-ссылки на токен. `verifier` берётся из ожидающего входа,
/// `state` обязан совпасть с тем, что мы выдали.
fn complete_login(text: &str) -> Res<()> {
    let (state, code) = parse_callback(text)?;
    let verifier = {
        let mut pending = PENDING_LOGIN.lock().unwrap();
        match pending.clone() {
            Some((v, s)) if s == state => {
                pending.take();
                v
            }
            Some(_) => return Err("SoundCloud: ссылка от другой попытки входа — нажмите «Войти в SoundCloud» ещё раз".into()),
            None => return Err("SoundCloud: вход не начат — нажмите «Войти в SoundCloud» ещё раз".into()),
        }
    };
    let tok = token_request(&[
        ("grant_type", "authorization_code"),
        ("client_id", LOGIN_CLIENT_ID),
        ("redirect_uri", REDIRECT_URI),
        ("code_verifier", &verifier),
        ("code", &code),
    ])?;
    let mut s = ScSession::default();
    apply_token(&mut s, tok);
    // Профиль подтягиваем, если api-v2 принял токен; иначе логин всё равно сохраняем.
    if let Ok(me) = me_with(&s.access_token) {
        s.username = me.username;
        s.avatar = me.avatar;
        s.permalink = me.permalink;
        if !me.id.is_empty() {
            s.user_id = me.id;
        }
    }
    let _ = crate::config::log(format!("SoundCloud: вход выполнен, user_id={}", s.user_id));
    set_session(Some(s));
    *likes_cache().lock().unwrap() = None;
    Ok(())
}

/// Вход по вставленной вручную ссылке `https://soundcloud.com/signin/callback?code=…&state=…`.
pub fn login_with_url(url: &str) -> Res<()> {
    complete_login(url)
}

/// Начать вход через браузер: запомнить PKCE-пару и вернуть ссылку авторизации.
/// Дальше пользователь открывает ссылку сам, а `login_with_url` принимает callback-адрес.
pub fn begin_login() -> Res<String> {
    let (verifier, challenge) = pkce_pair();
    let state = random_b64(16);
    *PENDING_LOGIN.lock().unwrap() = Some((verifier, state.clone()));
    Ok(format!(
        "{AUTHORIZE}?client_id={LOGIN_CLIENT_ID}&redirect_uri={}&response_type=code&code_challenge={challenge}&code_challenge_method=S256&state={state}",
        pct_encode(REDIRECT_URI)
    ))
}

/// Вход через системный браузер: PKCE, redirect — `https://soundcloud.com/signin/callback`
/// (у этого client_id зарегистрирован только такой адрес, loopback он отклоняет).
/// Страница callback код не принимает, поэтому после входа пользователь копирует адрес
/// из браузера (Ctrl+L, Ctrl+C), а мы ловим URL с `code=` из буфера и меняем его на токен.
/// Блокирующий — вызывать из фонового потока; ждёт до 5 минут.
pub fn login() -> Res<()> {
    #[cfg(not(target_os = "windows"))]
    return Err("SoundCloud: автоматический вход по буферу обмена есть только в Windows — скопируйте адрес из браузера и вставьте его на странице входа".into());
    let url = begin_login()?;
    let state = PENDING_LOGIN.lock().unwrap().as_ref().map(|(_, s)| s.clone()).unwrap_or_default();
    let _ = crate::config::log("SoundCloud: открываю браузер для входа");
    open_browser(&url);

    let deadline = Instant::now() + Duration::from_secs(300);
    let mut seen = String::new();
    loop {
        if Instant::now() > deadline {
            let mut pending = PENDING_LOGIN.lock().unwrap();
            if pending.as_ref().is_some_and(|(_, s)| *s == state) {
                *pending = None;
            }
            return Err("SoundCloud: время ожидания входа истекло — можно вставить скопированную ссылку в поле на странице входа".into());
        }
        let ours = PENDING_LOGIN.lock().unwrap().as_ref().is_some_and(|(_, s)| *s == state);
        if !ours {
            // Ссылку уже приняли вручную или вход отменён.
            return Err("SoundCloud: ожидание ссылки из браузера остановлено".into());
        }
        let clip = read_clipboard();
        if clip != seen && clip.contains("code=") && clip.contains("state=") {
            seen = clip.clone();
            if let Ok((st, _)) = parse_callback(&clip) {
                if st == state {
                    return complete_login(&clip);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

pub fn logout() {
    *PENDING_LOGIN.lock().unwrap() = None;
    set_session(None);
    *likes_cache().lock().unwrap() = None;
    audio_cache().lock().unwrap().clear();
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ScUser {
    pub id: String,
    pub username: String,
    pub avatar: String,
    pub followers: u64,
    pub track_count: u64,
    pub playlist_count: u64,
    pub permalink: String,
    pub verified: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ScPlaylist {
    pub id: String,
    pub title: String,
    pub author: String,
    pub author_id: String,
    pub track_count: u64,
    pub duration_ms: u64,
    pub cover: String,
    pub tracks: Vec<Track>,
}

/// `i1` → `i2`; размер остаётся `-large`: файлы крупнее ~16 КБ DPI тоже режет.
fn cover_uri(url: &str) -> String {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
        .replacen("i1.sndcdn.com", COVER_HOST, 1)
}

fn user_from(v: &Value) -> ScUser {
    let id = v["id"].as_i64().map(|n| n.to_string()).unwrap_or_default();
    ScUser {
        id,
        username: v["username"].as_str().unwrap_or_default().to_string(),
        avatar: v["avatar_url"].as_str().map(cover_uri).unwrap_or_default(),
        followers: v["followers_count"].as_u64().unwrap_or(0),
        track_count: v["track_count"].as_u64().unwrap_or(0),
        playlist_count: v["playlist_count"].as_u64().unwrap_or(0),
        permalink: v["permalink_url"].as_str().unwrap_or_default().to_string(),
        verified: v["verified"].as_bool().unwrap_or(false),
    }
}

fn playlist_from(v: &Value) -> ScPlaylist {
    let user = &v["user"];
    let tracks: Vec<Track> = v["tracks"]
        .as_array()
        .map(|a| a.iter().filter_map(track_from).collect())
        .unwrap_or_default();
    ScPlaylist {
        id: v["id"].as_i64().map(|n| n.to_string()).unwrap_or_default(),
        title: v["title"].as_str().unwrap_or_default().to_string(),
        author: user["username"].as_str().unwrap_or_default().to_string(),
        author_id: user["id"].as_i64().map(|n| n.to_string()).unwrap_or_default(),
        track_count: v["track_count"].as_u64().unwrap_or(tracks.len() as u64),
        duration_ms: v["duration"].as_u64().unwrap_or(0),
        cover: v["artwork_url"]
            .as_str()
            // У пользовательских плейлистов своей обложки часто нет — берём обложку первого трека.
            .or_else(|| {
                v["tracks"].as_array().and_then(|a| a.iter().find_map(|t| t["artwork_url"].as_str()))
            })
            .or_else(|| user["avatar_url"].as_str())
            .map(cover_uri)
            .unwrap_or_default(),
        tracks,
    }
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

fn bare_id(id: &str) -> &str {
    id.strip_prefix("sc:").unwrap_or(id)
}

pub fn search(text: &str) -> Res<Search> {
    let v = api_get("/search/tracks", &[("q", text), ("limit", "50"), ("app_locale", "ru")])?;
    let tracks = v["collection"].as_array().map(|a| a.iter().filter_map(track_from).collect()).unwrap_or_default();
    Ok(Search { tracks, ..Default::default() })
}

pub fn search_playlists(text: &str) -> Res<Vec<ScPlaylist>> {
    let v = api_get("/search/playlists", &[("q", text), ("limit", "24"), ("app_locale", "ru")])?;
    Ok(v["collection"].as_array().map(|a| a.iter().map(playlist_from).collect()).unwrap_or_default())
}

pub fn search_users(text: &str) -> Res<Vec<ScUser>> {
    let v = api_get("/search/users", &[("q", text), ("limit", "20"), ("app_locale", "ru")])?;
    Ok(v["collection"].as_array().map(|a| a.iter().map(user_from).collect()).unwrap_or_default())
}

pub fn playlist(id: &str) -> Res<ScPlaylist> {
    let path = format!("/playlists/{}", bare_id(id));
    // Приватные и секретные плейлисты анонимно отдают 404 — с токеном открываются.
    let mut v = if is_logged_in() {
        api_auth(reqwest::Method::GET, &path, &[]).or_else(|_| api_get(&path, &[]))?
    } else {
        api_get(&path, &[])?
    };
    // В JSON плейлиста полные данные только у первых ~5 треков, остальные — заглушки с id;
    // догружаем недостающие пачками через /tracks?ids=.
    let missing: Vec<String> = v["tracks"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|t| t["title"].as_str().unwrap_or("").is_empty())
                .filter_map(|t| t["id"].as_i64().map(|n| n.to_string()))
                .collect()
        })
        .unwrap_or_default();
    if !missing.is_empty() {
        let mut full: std::collections::HashMap<i64, Value> = std::collections::HashMap::new();
        for chunk in missing.chunks(50) {
            let ids = chunk.join(",");
            let got = if is_logged_in() {
                api_auth(reqwest::Method::GET, "/tracks", &[("ids", ids.as_str())])
                    .or_else(|_| api_get("/tracks", &[("ids", ids.as_str())]))
            } else {
                api_get("/tracks", &[("ids", ids.as_str())])
            };
            if let Ok(res) = got {
                let arr = res
                    .get("collection")
                    .and_then(|c| c.as_array())
                    .or_else(|| res.as_array())
                    .cloned()
                    .unwrap_or_default();
                for t in arr {
                    if let Some(id) = t["id"].as_i64() {
                        full.insert(id, t);
                    }
                }
            }
        }
        if let Some(arr) = v["tracks"].as_array_mut() {
            for t in arr.iter_mut() {
                if t["title"].as_str().unwrap_or("").is_empty() {
                    if let Some(f) = t["id"].as_i64().and_then(|id| full.get(&id)) {
                        *t = f.clone();
                    }
                }
            }
        }
    }
    Ok(playlist_from(&v))
}

fn me_with(token: &str) -> Res<ScUser> {
    let cid = client_id()?;
    let resp = http()
        .get(format!("{API}/me"))
        .query(&[("client_id", cid.as_str())])
        .header(reqwest::header::AUTHORIZATION, format!("OAuth {token}"))
        .send()
        .map_err(|e| format!("SoundCloud: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("SoundCloud: /me ответил {}", resp.status().as_u16()));
    }
    let v: Value = resp.json().map_err(|e| format!("SoundCloud: {e}"))?;
    Ok(user_from(&v))
}

pub fn me() -> Res<ScUser> {
    let token = fresh_token()?.ok_or("SoundCloud: войдите в аккаунт")?;
    me_with(&token)
}

pub fn user(id: &str) -> Res<ScUser> {
    let v = api_get(&format!("/users/{}", bare_id(id)), &[])?;
    Ok(user_from(&v))
}

pub fn user_tracks(id: &str) -> Res<Vec<Track>> {
    let v = api_get(&format!("/users/{}/tracks", bare_id(id)), &[("limit", "50"), ("linked_partitioning", "1")])?;
    Ok(v["collection"].as_array().map(|a| a.iter().filter_map(track_from).collect()).unwrap_or_default())
}

fn get_json(url: &str) -> Res<Value> {
    http()
        .get(url)
        .send()
        .and_then(|r| r.text())
        .map_err(|e| format!("SoundCloud: {e}"))?
        .parse::<Value>()
        .map_err(|e| format!("SoundCloud: непонятный ответ ({e})"))
}

/// Плейлисты пользователя: приватные и секретные видны только с токеном.
pub fn user_playlists(id: &str) -> Res<Vec<ScPlaylist>> {
    let path = format!("/users/{}/playlists", bare_id(id));
    let params = [("limit", "50"), ("linked_partitioning", "1")];
    let v = if is_logged_in() {
        match api_auth(reqwest::Method::GET, &path, &params) {
            Ok(v) => v,
            Err(e) => {
                crate::config::log(format!("SoundCloud: плейлисты с токеном не пришли ({e}), пробую без входа"));
                api_get(&path, &params)?
            }
        }
    } else {
        api_get(&path, &params)?
    };
    Ok(v["collection"].as_array().map(|a| a.iter().map(playlist_from).collect()).unwrap_or_default())
}

/// Похожие треки — основа для «Моей волны» (эндпоинта станций у SoundCloud нет).
pub fn related(id: &str) -> Res<Vec<Track>> {
    let v = api_get(&format!("/tracks/{}/related", bare_id(id)), &[("limit", "25"), ("linked_partitioning", "1")])?;
    Ok(v["collection"].as_array().map(|a| a.iter().filter_map(track_from).collect()).unwrap_or_default())
}

/// Чарт SoundCloud (запасной источник, когда истории и лайков ещё нет).
fn chart_tracks() -> Res<Vec<Track>> {
    let v = api_get("/charts", &[("kind", "trending"), ("genre", "soundcloud:genres:all-music"), ("limit", "30")])?;
    Ok(v["collection"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|it| if it.get("track").is_some() { track_from(&it["track"]) } else { track_from(it) })
                .filter(|t| t.id.starts_with("sc:"))
                .collect()
        })
        .unwrap_or_default())
}

/// «Моя волна»: похожие треки на основе текущего трека, истории и лайков SoundCloud;
/// если истории нет (только запустили) — берём поиск/чарт, чтобы волна собралась всегда.
pub fn wave_tracks(current: Option<String>) -> Res<Vec<Track>> {
    let mut seeds: Vec<String> = Vec::new();
    if let Some(id) = current {
        if id.starts_with("sc:") {
            seeds.push(bare_id(&id).to_string());
        }
    }
    for t in history_list().into_iter().chain(local_likes()) {
        // Треки YouTube Music в SoundCloud-волну не годятся как опора.
        if !t.id.starts_with("sc:") {
            continue;
        }
        let key = bare_id(&t.id).to_string();
        if !seeds.contains(&key) {
            seeds.push(key);
        }
    }
    let mut fallback: Vec<Track> = Vec::new();
    if seeds.is_empty() {
        let mut found = search("lofi").map(|s| s.tracks).unwrap_or_default();
        if found.is_empty() {
            found = search("music").map(|s| s.tracks).unwrap_or_default();
        }
        if found.is_empty() {
            found = chart_tracks().unwrap_or_default();
        }
        let _ = crate::config::log(format!("SoundCloud: волна без истории — опорных треков {}", found.len()));
        seeds = found.iter().take(4).map(|t| bare_id(&t.id).to_string()).collect();
        fallback = found;
    }
    let mut out: Vec<Track> = Vec::new();
    let mut seen: HashSet<String> = seeds.iter().cloned().collect();
    let mut last_err = String::new();
    for seed in seeds.iter().take(4) {
        let list = match related(seed) {
            Ok(list) => list,
            Err(e) => {
                last_err = e;
                continue;
            }
        };
        for t in list {
            if seen.insert(bare_id(&t.id).to_string()) {
                out.push(t);
            }
            if out.len() >= 60 {
                break;
            }
        }
        if out.len() >= 60 {
            break;
        }
    }
    if out.is_empty() {
        // related не ответил — волной становится то, что уже нашли (поиск/чарт).
        out = fallback;
    }
    if out.is_empty() {
        let _ = crate::config::log(format!("SoundCloud: волна не собралась — related: {last_err}"));
        return Err("SoundCloud: не удалось собрать волну".into());
    }
    crate::player::shuffle(&mut out);
    Ok(out)
}

// ---------------------------------------------------------------------------
// Лайки: список читается анонимно, постановка/снятие — только с токеном
// ---------------------------------------------------------------------------

fn likes_cache() -> &'static Mutex<Option<HashSet<String>>> {
    static C: OnceLock<Mutex<Option<HashSet<String>>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

fn liked_ids() -> Vec<String> {
    // Лайки YouTube хранятся с id "yt:…", а is_liked ищет ключ "sc:yt:…".
    store()
        .lock()
        .unwrap()
        .liked
        .iter()
        .map(|s| if s.id.starts_with("yt:") || s.id.starts_with("vk:") { format!("sc:{}", s.id) } else { s.id.clone() })
        .collect()
}

pub fn sync_vk_likes(tracks: &[Track]) {
    with_file(|f| {
        let rest: Vec<ScSavedTrack> = f
            .liked
            .iter()
            .filter(|x| !x.id.starts_with("vk:") && !x.id.starts_with("sc:vk:"))
            .cloned()
            .collect();
        let mut merged: Vec<ScSavedTrack> = tracks.iter().map(ScSavedTrack::from_track).collect();
        merged.extend(rest);
        f.liked = merged;
    });
    sync_likes_cache();
}

fn sync_likes_cache() {
    let ids: HashSet<String> = liked_ids().into_iter().collect();
    *likes_cache().lock().unwrap() = Some(ids);
}

pub fn local_likes() -> Vec<Track> {
    store().lock().unwrap().liked.iter().map(|s| s.to_track()).collect()
}

/// Все страницы лайков аккаунта: api-v2 отдаёт их по `next_href`, а не одним куском.
fn liked_pages(user_id: &str) -> Res<Vec<Track>> {
    let mut v = api_get(&format!("/users/{user_id}/likes"), &[("limit", "200"), ("linked_partitioning", "1")])?;
    let mut tracks: Vec<Track> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for _ in 0..30 {
        for it in v["collection"].as_array().into_iter().flatten() {
            let t = if it.get("track").is_some() { &it["track"] } else { it };
            if let Some(track) = track_from(t) {
                if seen.insert(track.id.clone()) {
                    tracks.push(track);
                }
            }
        }
        let Some(next) = v["next_href"].as_str().filter(|s| !s.is_empty()) else { break };
        // В next_href нет client_id — без него api-v2 отвечает 401 и пустым телом.
        let url = if next.contains("client_id=") {
            next.to_string()
        } else {
            format!("{next}&client_id={}", client_id()?)
        };
        v = get_json(&url)?;
    }
    Ok(tracks)
}

/// Понравившиеся: с аккаунтом — из SoundCloud, без него — локальные из sc.json.
pub fn liked_tracks() -> Res<Vec<Track>> {
    if let Some(s) = session() {
        if !s.user_id.is_empty() {
            match liked_pages(&s.user_id) {
                Ok(tracks) => {
                    let saved: Vec<ScSavedTrack> = tracks.iter().map(ScSavedTrack::from_track).collect();
                    // Только добавляем недостающее из аккаунта: в f.liked лежат и лайки YouTube Music,
                    // и локальные лайки SoundCloud, не дошедшие до сервера.
                    with_file(|f| {
                        let mut merged = saved;
                        for old in &f.liked {
                            if !merged.iter().any(|x| x.id == old.id) {
                                merged.push(old.clone());
                            }
                        }
                        f.liked = merged;
                    });
                    sync_likes_cache();
                    return Ok(local_likes()
                        .into_iter()
                        .filter(|t| !t.id.starts_with("yt:") && !t.id.starts_with("sc:yt:") && !t.id.starts_with("vk:"))
                        .collect());
                }
                Err(e) => crate::config::log(format!("SoundCloud: лайки из аккаунта не загрузились ({e}), беру локальные")),
            }
        }
    }
    sync_likes_cache();
    Ok(local_likes()
        .into_iter()
        .filter(|t| !t.id.starts_with("yt:") && !t.id.starts_with("sc:yt:") && !t.id.starts_with("vk:"))
        .collect())
}

pub fn is_liked(track_id: &str) -> bool {
    let key = format!("sc:{}", bare_id(track_id));
    let mut cache = likes_cache().lock().unwrap();
    if cache.is_none() {
        *cache = Some(liked_ids().into_iter().collect());
    }
    cache.as_ref().is_some_and(|set| set.contains(&key))
}

/// Лайк: если есть вход — пробуем и в SoundCloud, но всегда сохраняем локально,
/// чтобы лайк не терялся при отказе токена. Ошибка аккаунта возвращается вызывающему
/// (локальный лайк уже сохранён) — UI показывает честный тост.
pub fn set_like(t: &Track, liked: bool) -> Res<()> {
    let key = format!("sc:{}", bare_id(&t.id));
    let mut remote: Res<()> = Ok(());
    if let Some(s) = session() {
        if !s.user_id.is_empty() {
            // Веб-эндпоинт: старый `/users/{id}/likes/tracks/{track}` отвечает 404.
            let method = if liked { reqwest::Method::PUT } else { reqwest::Method::DELETE };
            if let Err(e) = api_auth(method, &format!("/users/{}/track_likes/{}", s.user_id, bare_id(&t.id)), &[]) {
                // Снятие лайка, которого нет на сервере (локальный лайк после 403 PUT), — не ошибка.
                if liked || !e.contains("ошибка 404") {
                    crate::config::log(format!("SoundCloud: лайк не ушёл в аккаунт ({e})"));
                    remote = Err(e);
                }
            }
        }
    }
    let mut cache = likes_cache().lock().unwrap();
    let set = cache.get_or_insert_with(|| liked_ids().into_iter().collect());
    if liked {
        set.insert(key.clone());
    } else {
        set.remove(&key);
    }
    drop(cache);
    with_file(|f| {
        f.liked.retain(|x| x.id != key);
        if liked {
            f.liked.insert(0, ScSavedTrack::from_track(t));
        }
    });
    remote
}

/// Лайк без SoundCloud API (YouTube Music): только локальные лайки в sc.json.
/// `like_touched` хранит время снятых лайков (чтобы отставший ответ аккаунта их не вернул).
pub fn set_local_like(t: &Track, liked: bool) {
    let key = format!("sc:{}", bare_id(&t.id));
    let yt = t.id.starts_with("yt:");
    let now = crate::config::now_secs();
    let mut cache = likes_cache().lock().unwrap();
    let set = cache.get_or_insert_with(|| liked_ids().into_iter().collect());
    if liked {
        set.insert(key.clone());
    } else {
        set.remove(&key);
    }
    drop(cache);
    with_file(|f| {
        f.liked.retain(|x| x.id != key && x.id != t.id);
        if liked {
            f.liked.insert(0, ScSavedTrack::from_track(t));
        }
        if yt {
            if liked {
                f.like_touched.remove(&t.id);
            } else {
                f.like_touched.insert(t.id.clone(), now);
            }
            f.like_touched.retain(|_, at| now.saturating_sub(*at) < 300);
        }
    });
}

// ---------------------------------------------------------------------------
// История прослушивания (локальная, новые сверху)
// ---------------------------------------------------------------------------

const HISTORY_MAX: usize = 60;

pub fn history_add(t: &Track) {
    with_file(|f| {
        f.history.retain(|x| x.id != t.id);
        f.history.insert(0, ScSavedTrack::from_track(t));
        f.history.truncate(HISTORY_MAX);
    });
}

pub fn history_list() -> Vec<Track> {
    store().lock().unwrap().history.iter().map(|s| s.to_track()).collect()
}

/// Запомнить найденную длительность трека в истории и лайках (у треков из поиска YouTube она 0).
pub fn fix_duration(id: &str, dur_ms: u64) {
    if dur_ms == 0 {
        return;
    }
    with_file(|f| {
        for x in f.history.iter_mut().chain(f.liked.iter_mut()) {
            if x.id == id && x.duration_ms == 0 {
                x.duration_ms = dur_ms;
            }
        }
    });
}

/// Поправить автора/ссылку на исполнителя в истории и лайках (старые записи YouTube Music
/// сохранились с заглушкой и без artist_list).
pub fn fix_metadata(id: &str, artists: &str, channel_id: &str) {
    if artists.is_empty() {
        return;
    }
    with_file(|f| {
        for x in f.history.iter_mut().chain(f.liked.iter_mut()) {
            if x.id != id {
                continue;
            }
            let placeholder = x.artists.is_empty() || x.artists == "YouTube Music" || x.artists == "YouTube";
            if placeholder || x.artists != artists {
                x.artists = artists.to_string();
            }
            let need_link = !channel_id.is_empty()
                && (x.artist_list.is_empty()
                    || x.artist_list.iter().all(|a| a.name.is_empty() || a.name == "YouTube Music" || a.id.is_empty()));
            if need_link {
                x.artist_list = vec![SavedArtist { id: channel_id.to_string(), name: artists.to_string() }];
            }
        }
    });
}

pub fn history_clear() {
    with_file(|f| f.history.clear());
}

// ---------------------------------------------------------------------------
// Звук: прогрессив или HLS (fMP4), кусками по 16 КБ; релей Cloudflare Worker
// ---------------------------------------------------------------------------

fn audio_cache() -> &'static Mutex<Vec<(String, Arc<Vec<u8>>)>> {
    static C: OnceLock<Mutex<Vec<(String, Arc<Vec<u8>>)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(Vec::new()))
}

// Дисковый кэш прослушанных треков: повторное включение — мгновенно, без сети.
const CACHE_MAX_BYTES: u64 = 600 << 20;
const CACHE_MAX_FILES: usize = 300;

fn cache_dir() -> PathBuf {
    crate::config::dir().join("sc_cache")
}

pub(crate) fn load_disk(id: &str) -> Option<Vec<u8>> {
    let data = std::fs::read(cache_dir().join(format!("{}.m4a", bare_id(id)))).ok()?;
    if data.is_empty() {
        return None;
    }
    remember_audio(id, data.clone());
    Some(data)
}

pub(crate) fn save_disk(id: &str, data: &[u8]) {
    let dir = cache_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let tmp = dir.join(format!("{}.tmp", bare_id(id)));
    if std::fs::write(&tmp, data).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if std::fs::rename(&tmp, dir.join(format!("{}.m4a", bare_id(id)))).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    // Чистка: сначала самые старые, пока не уложимся в лимиты.
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .filter_map(|e| {
            let e = e.ok()?;
            let meta = e.metadata().ok()?;
            if !meta.is_file() || e.file_name().to_string_lossy().ends_with(".tmp") {
                return None;
            }
            Some((meta.modified().ok()?, meta.len(), e.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= CACHE_MAX_BYTES && files.len() <= CACHE_MAX_FILES {
        return;
    }
    files.sort_by_key(|f| f.0);
    let mut count = files.len();
    for (_, len, path) in files {
        if total <= CACHE_MAX_BYTES && count <= CACHE_MAX_FILES {
            break;
        }
        let _ = std::fs::remove_file(&path);
        total = total.saturating_sub(len);
        count -= 1;
    }
}

pub fn economy() -> bool {
    store().lock().unwrap().economy
}

pub fn set_economy(on: bool) {
    with_file(|f| f.economy = on);
}

pub fn yt_quality() -> String {
    let q = store().lock().unwrap().yt_quality.clone();
    if q.is_empty() { default_yt_quality() } else { q }
}

pub fn set_yt_quality(q: &str) {
    let q = q.to_string();
    with_file(|f| f.yt_quality = q);
}

pub fn yt_auth() -> Option<crate::yt::YtAuth> {
    store().lock().unwrap().yt_auth.clone()
}

pub fn set_yt_auth(a: Option<crate::yt::YtAuth>) {
    with_file(|f| f.yt_auth = a);
}

/// Синхронизировать локальные лайки YouTube Music со списком из аккаунта («Мне нравится»).
/// Только добавляем недостающее из аккаунта и не удаляем локальные лайки: ответ аккаунта
/// бывает устаревшим/частичным (или без входа вовсе), и раньше это стирало список.
/// Недавно снятые лайки (до 5 мин) не возвращаются отставшим ответом.
pub fn sync_yt_likes(tracks: &[Track]) {
    let now = crate::config::now_secs();
    with_file(|f| {
        let recent_unlike = |id: &str| f.like_touched.get(id).is_some_and(|at| now.saturating_sub(*at) < 300);
        let local: Vec<ScSavedTrack> = f
            .liked
            .iter()
            .filter(|x| x.id.starts_with("yt:") || x.id.starts_with("sc:yt:"))
            .cloned()
            .collect();
        let mut merged: Vec<Track> = Vec::new();
        for t in tracks {
            if recent_unlike(&t.id) || merged.iter().any(|m| m.id == t.id) {
                continue;
            }
            let mut t = t.clone();
            if let Some(s) = local.iter().find(|s| s.id == t.id) {
                if t.duration_ms == 0 && s.duration_ms > 0 {
                    t.duration_ms = s.duration_ms;
                }
                let placeholder = t.artists.is_empty() || t.artists == "YouTube Music" || t.artists == "YouTube";
                if placeholder && !s.artists.is_empty() && s.artists != "YouTube Music" && s.artists != "YouTube" {
                    t.artists = s.artists.clone();
                    let names: Vec<Named> = s.artist_list.iter().map(|a| Named { id: a.id.clone(), name: a.name.clone() }).collect();
                    if !names.is_empty() {
                        t.artist_list = names;
                    }
                }
            }
            merged.push(t);
        }
        for s in &local {
            if recent_unlike(&s.id) || merged.iter().any(|m| m.id == s.id) {
                continue;
            }
            merged.push(s.to_track());
        }
        // Старые записи YT могли храниться и как "yt:…", и как "sc:yt:…".
        f.liked.retain(|x| !x.id.starts_with("yt:") && !x.id.starts_with("sc:yt:"));
        let mut fresh: Vec<ScSavedTrack> = merged.iter().map(ScSavedTrack::from_track).collect();
        fresh.extend(std::mem::take(&mut f.liked));
        f.liked = fresh;
        f.like_touched.retain(|_, at| now.saturating_sub(*at) < 300);
    });
    sync_likes_cache();
}

/// (байты на диске, число файлов) в кэше треков.
pub fn cache_info() -> (u64, usize) {
    let Ok(rd) = std::fs::read_dir(cache_dir()) else { return (0, 0) };
    let mut bytes = 0u64;
    let mut files = 0usize;
    for e in rd.flatten() {
        let Ok(meta) = e.metadata() else { continue };
        if meta.is_file() && !e.file_name().to_string_lossy().ends_with(".tmp") {
            bytes += meta.len();
            files += 1;
        }
    }
    (bytes, files)
}

pub fn clear_cache() {
    audio_cache().lock().unwrap().clear();
    let Ok(rd) = std::fs::read_dir(cache_dir()) else { return };
    for e in rd.flatten() {
        let _ = std::fs::remove_file(e.path());
    }
}

fn cached_audio(id: &str) -> Option<Vec<u8>> {
    let id = bare_id(id);
    {
        let mut cache = audio_cache().lock().unwrap();
        if let Some(pos) = cache.iter().position(|(k, _)| k == id) {
            let (_, data) = cache.remove(pos);
            let out = data.as_ref().clone();
            cache.push((id.to_string(), data));
            return Some(out);
        }
    }
    load_disk(id)
}

fn remember_audio(id: &str, data: Vec<u8>) {
    let mut cache = audio_cache().lock().unwrap();
    cache.retain(|(k, _)| k != id);
    cache.push((id.to_string(), Arc::new(data)));
    while cache.len() > AUDIO_CACHE {
        cache.remove(0);
    }
}

/// `id` — без префикса `sc:`.
pub fn track_audio(id: &str) -> Res<Vec<u8>> {
    let id = bare_id(id);
    if let Some(data) = cached_audio(id) {
        return Ok(data);
    }
    let v = api_get(&format!("/tracks/{id}"), &[])?;
    let auth = v["track_authorization"].as_str().unwrap_or_default();
    let list = v["media"]["transcodings"].as_array().ok_or("SoundCloud: трек закрыт по региону или удалён")?;
    let Some(t) = pick_transcoding(list, economy()) else {
        return Err(if encrypted_only(list) {
            "SoundCloud: трек в зашифрованном потоке (DRM) — пропускаю".into()
        } else {
            "SoundCloud: нет доступных транскодингов".into()
        });
    };
    let data = if t["format"]["protocol"].as_str() == Some("progressive") {
        let url = resolve(t, auth)?;
        fetch(&url)?
    } else {
        hls(t, auth)?
    };
    save_disk(id, &data);
    remember_audio(id, data.clone());
    Ok(data)
}

/// Потоковый SoundCloud-трек (HLS fMP4): буфер отдаём сразу после разбора манифеста,
/// а init-сегмент и data-сегменты фоновый поток качает по очереди (первый чанк 16 КБ
/// с ретраями, остальные — параллельно) и дописывает в буфер по порядку.
/// Так первый звук идёт через ~1 с, а не после заголовков всех 40+ сегментов.
pub fn track_stream(id: &str) -> Res<Arc<crate::stream::Buf>> {
    let started = std::time::Instant::now();
    let id = bare_id(id);
    if let Some(data) = cached_audio(id) {
        return Ok(crate::stream::Buf::complete_bytes(data));
    }
    let v = api_get(&format!("/tracks/{id}"), &[])?;
    let auth = v["track_authorization"].as_str().unwrap_or_default().to_string();
    let list = v["media"]["transcodings"].as_array().ok_or("SoundCloud: трек закрыт по региону или удалён")?;
    let Some(t) = pick_transcoding(list, economy()) else {
        return Err(if encrypted_only(list) {
            "SoundCloud: трек в зашифрованном потоке (DRM) — пропускаю".into()
        } else {
            "SoundCloud: нет доступных транскодингов".into()
        });
    };
    if t["format"]["protocol"].as_str() != Some("hls") {
        let url = resolve(t, &auth)?;
        let data = fetch(&url)?;
        save_disk(id, &data);
        remember_audio(id, data.clone());
        return Ok(crate::stream::Buf::complete_bytes(data));
    }
    let manifest = resolve(t, &auth)?;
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
    let mut urls = Vec::new();
    if let Some(init) = init {
        urls.push(init);
    }
    urls.extend(segments);
    let buf = crate::stream::Buf::streaming(None).map_err(|e| format!("SoundCloud: {e}"))?;
    let write_buf = buf.clone();
    let id = id.to_string();
    std::thread::spawn(move || {
        let mut all: Vec<u8> = Vec::new();
        let mut err: Option<String> = None;
        let mut logged = false;
        for u in &urls {
            let data = match fetch_segment(u, LIMIT as u64) {
                Ok(d) => d,
                Err(e) => {
                    err = Some(e);
                    break;
                }
            };
            if all.len() + data.len() > LIMIT {
                err = Some("SoundCloud: трек слишком длинный для буфера".into());
                break;
            }
            all.extend_from_slice(&data);
            if let Err(e) = write_buf.push(&data) {
                err = Some(format!("SoundCloud: {e}"));
                break;
            }
            if !logged {
                logged = true;
                let _ = crate::config::log(format!("SoundCloud: поток {id} старт через {} мс", started.elapsed().as_millis()));
            }
        }
        match err {
            Some(e) => write_buf.fail(e),
            None => {
                write_buf.finish();
                save_disk(&id, &all);
                remember_audio(&id, all);
            }
        }
    });
    Ok(buf)
}

/// Один HLS-сегмент целиком: первый чанк (размер узнаём из Content-Range),
/// затем остальные чанки параллельно.
fn fetch_segment(url: &str, limit: u64) -> Res<Vec<u8>> {
    let (head, total) = retry(|| fetch_part(url, 0, CHUNK - 1))?;
    let total = total.unwrap_or(head.len() as u64).max(head.len() as u64);
    if total > limit {
        return Err("SoundCloud: трек слишком длинный для буфера".into());
    }
    let ranges: Vec<(u64, u64)> = (CHUNK..total).step_by(CHUNK as usize).map(|from| (from, (from + CHUNK - 1).min(total - 1))).collect();
    if ranges.is_empty() {
        return Ok(head);
    }
    let parts = parallel_map(&ranges, |&(from, to)| fetch_part(url, from, to))?;
    let mut out = head;
    for (data, _) in parts {
        out.extend_from_slice(&data);
    }
    Ok(out)
}

/// Обычный (не зашифрованный) транскодинг: HLS mp4 → любой HLS → progressive.
/// `economy` просит lq-поток (96 kbps); если его нет — падаем на обычный выбор.
fn pick_transcoding(list: &[Value], economy: bool) -> Option<&Value> {
    let mp4 = |t: &&Value| {
        t["format"]["protocol"].as_str() == Some("hls") && t["format"]["mime_type"].as_str().is_some_and(|m| m.contains("mp4"))
    };
    let want = if economy { "lq" } else { "sq" };
    list.iter()
        .find(|t| mp4(t) && t["quality"].as_str() == Some(want))
        .or_else(|| list.iter().find(|t| mp4(t)))
        .or_else(|| list.iter().find(|t| t["format"]["protocol"].as_str() == Some("hls")))
        .or_else(|| list.iter().find(|t| t["format"]["protocol"].as_str() == Some("progressive")))
}

/// Часть треков SoundCloud отдаётся только зашифрованными потоками (cbcs/DRM).
fn encrypted_only(list: &[Value]) -> bool {
    pick_transcoding(list, false).is_none()
        && list.iter().any(|t| t["format"]["protocol"].as_str().is_some_and(|p| p.contains("encrypted")))
}

/// Ссылку открывает `client_id`, а иногда ещё и `track_authorization`.
fn with_auth(url: &str, auth: &str) -> Res<String> {
    let sep = if url.contains('?') { '&' } else { '?' };
    let mut full = format!("{url}{sep}client_id={}", client_id()?);
    if !auth.is_empty() {
        full.push_str("&track_authorization=");
        full.push_str(auth);
    }
    Ok(full)
}

/// Транскодинг отдаёт JSON `{"url": "..."}` — это уже ссылка на медиа-поток.
fn resolve(t: &Value, auth: &str) -> Res<String> {
    let url = with_auth(t["url"].as_str().ok_or("SoundCloud: нет ссылки на трек")?, auth)?;
    // JSON маленький и идёт с api-v2 — релей здесь не нужен, только лишний хоп.
    let body = http()
        .get(&url)
        .send()
        .and_then(|r| r.error_for_status()?.bytes())
        .map_err(|e| format!("SoundCloud: {e}"))?;
    let text = String::from_utf8_lossy(&body).into_owned();
    find_after(&text, "\"url\":\"").map(|u| u.replace("\\/", "/")).ok_or_else(|| "SoundCloud: не удалось получить ссылку на поток".into())
}

fn relay_target(url: &str) -> Option<String> {
    let relay = relay_url();
    if relay.is_empty() {
        None
    } else {
        Some(format!("{relay}?u={}", pct_encode(url)))
    }
}

/// Медиа-запрос: через релей одним потоком, иначе кусками по 16 КБ.
fn fetch(url: &str) -> Res<Vec<u8>> {
    if let Some(target) = relay_target(url) {
        let resp = http()
            .get(&target)
            .send()
            .map_err(|e| format!("SoundCloud (релей): {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("SoundCloud (релей): ответ {}", status.as_u16()));
        }
        return resp.bytes().map(|b| b.to_vec()).map_err(|e| format!("SoundCloud (релей): {e}"));
    }
    let urls = [url.to_string()];
    fetch_segments(&urls)?.pop().ok_or_else(|| "SoundCloud: пустой ответ".to_string())
}

/// HLS/fMP4: init-сегмент + dataNNN.m4s склеиваются в один буфер.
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

/// Хвост `Content-Range: bytes 0-16383/122679` -> общий размер.
fn total_of(content_range: &str) -> Option<u64> {
    content_range.rsplit('/').next()?.trim().parse().ok()
}

/// shortcut: DPI (РФ) режет ответ длиннее ~16–22 КБ — Range по 16 КБ надёжен.
/// Сегменты качаются параллельно; после появления релея `fetch_part` не используется.
fn fetch_part(url: &str, from: u64, to: u64) -> Res<(Vec<u8>, Option<u64>)> {
    let resp = chunk_http()
        .get(url)
        .header(reqwest::header::RANGE, format!("bytes={from}-{to}"))
        .send()
        .map_err(|e| format!("SoundCloud: {e}"))?
        .error_for_status()
        .map_err(|e| format!("SoundCloud: {e}"))?;
    let status = resp.status();
    let total = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(total_of);
    let content_len = resp.content_length();
    let bytes = resp.bytes().map(|b| b.to_vec()).map_err(|e| format!("SoundCloud: {e}"))?;
    if status.as_u16() == 200 && from == 0 {
        return Ok((bytes, content_len));
    }
    let want = match total {
        Some(t) => to.min(t.saturating_sub(1)).saturating_sub(from) + 1,
        None => to - from + 1,
    };
    if bytes.len() as u64 != want {
        return Err(format!("SoundCloud: короткий ответ {}/{}", bytes.len(), want));
    }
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

/// Куски качаются параллельно: последовательно трек собирается секундами.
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
        .map(|slot| slot.into_inner().unwrap().ok_or_else(|| "SoundCloud: потерялся сегмент".to_string()))
        .collect()
}

/// Забрать файлы из SoundCloud. Через релей — целым ответом, напрямую — кусками.
fn fetch_segments(urls: &[String]) -> Res<Vec<Vec<u8>>> {
    if let Some(_) = relay_target(urls.first().map(String::as_str).unwrap_or_default()) {
        return parallel_map(urls, |u| fetch(u));
    }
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
    fn pkce_matches_rfc_vector() {
        // RFC 7636, приложение B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let (v, c) = pkce_pair();
        assert_eq!(URL_SAFE_NO_PAD.encode(Sha256::digest(v.as_bytes())), c);
        assert!(v.len() >= 43 && !c.is_empty());
    }

    #[test]
    fn query_param_encoding() {
        let url = "http://127.0.0.1:8765/callback";
        assert_eq!(pct_encode(url), "http%3A%2F%2F127.0.0.1%3A8765%2Fcallback");
        assert_eq!(pct_encode("a-b_c.d~"), "a-b_c.d~");
        let q = parse_query("code=abc%2Fdef&state=x+y&error=");
        assert_eq!(q.get("code").map(String::as_str), Some("abc/def"));
        assert_eq!(q.get("state").map(String::as_str), Some("x y"));
    }

    #[test]
    fn user_id_and_user_fields_are_parsed() {
        assert_eq!(
            user_id_from_token("hdr.eyJzdWIiOiJzb3VuZGNsb3VkOnVzZXJzOjE0MjA0NjAzMzEifQ.sig"),
            "1420460331"
        );
        let v: Value = serde_json::from_str(
            r#"{"id":7,"username":"u","avatar_url":"https://i1.sndcdn.com/a-large.jpg","followers_count":12,"track_count":3,"playlist_count":2,"permalink_url":"https://soundcloud.com/u","verified":true}"#,
        )
        .unwrap();
        let u = user_from(&v);
        assert_eq!(u.id, "7");
        assert_eq!(u.avatar, "i2.sndcdn.com/a-large.jpg");
        assert_eq!(u.followers, 12);
        assert!(u.verified);
    }

    #[test]
    fn playlist_fields_are_parsed() {
        let v: Value = serde_json::from_str(
            r#"{"id":99,"title":"Mix","track_count":2,"duration":61000,"artwork_url":"https://i1.sndcdn.com/p-large.jpg","user":{"id":5,"username":"auth"},"tracks":[{"id":1,"title":"t","duration":1000,"user":{"id":5,"username":"auth"}}]}"#,
        )
        .unwrap();
        let p = playlist_from(&v);
        assert_eq!(p.id, "99");
        assert_eq!(p.author, "auth");
        assert_eq!(p.cover, "i2.sndcdn.com/p-large.jpg");
        assert_eq!(p.tracks.len(), 1);
        assert_eq!(p.tracks[0].id, "sc:1");
        assert_eq!(bare_id("sc:123"), "123");
        assert_eq!(bare_id("123"), "123");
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

    #[test]
    fn picks_unencrypted_transcoding_only() {
        let enc = serde_json::json!([{"format":{"protocol":"cbc-encrypted-hls","mime_type":"audio/mp4"}}]);
        let list = enc.as_array().unwrap();
        assert!(pick_transcoding(list, false).is_none());
        assert!(encrypted_only(list));
        let mixed = serde_json::json!([
            {"format":{"protocol":"cbcs-encrypted-hls","mime_type":"audio/mp4"}},
            {"format":{"protocol":"hls","mime_type":"audio/mp4; codecs=\"mp4a.40.2\""},"quality":"sq"}
        ]);
        let list = mixed.as_array().unwrap();
        assert_eq!(pick_transcoding(list, false).unwrap()["format"]["protocol"], "hls");
        assert!(!encrypted_only(list));
        // Экономный режим берёт lq, если он есть, иначе откатывается на sq.
        let both = serde_json::json!([
            {"format":{"protocol":"hls","mime_type":"audio/mp4"},"quality":"sq"},
            {"format":{"protocol":"hls","mime_type":"audio/mp4"},"quality":"lq"}
        ]);
        let list = both.as_array().unwrap();
        assert_eq!(pick_transcoding(list, true).unwrap()["quality"], "lq");
        assert_eq!(pick_transcoding(list, false).unwrap()["quality"], "sq");
    }

    #[test]
    #[ignore]
    fn real_hls_track_decodes() {
        let data = track_audio("2398021050").expect("audio");
        eprintln!("bytes: {}, head: {:?}", data.len(), &data[..data.len().min(24)]);
        let buf = crate::stream::Buf::complete_bytes(data);
        match crate::audio_decoder::Decoder::new(buf.reader()) {
            Ok(_) => eprintln!("decode ok"),
            Err(e) => panic!("decode failed: {e}"),
        }
    }

    #[test]
    #[ignore]
    fn stream_decodes_before_full_download() {
        let t0 = std::time::Instant::now();
        let buf = track_stream("2398021050").expect("stream");
        eprintln!("stream buf after {:?}, complete={}", t0.elapsed(), buf.complete());
        let mut dec = crate::audio_decoder::Decoder::new(buf.reader()).expect("decoder");
        let first: Vec<f32> = dec.by_ref().take(4096).collect();
        eprintln!("first samples {} after {:?}, complete={}", first.len(), t0.elapsed(), buf.complete());
        assert!(!first.is_empty());
        let rest = dec.count();
        eprintln!("decoded rest {} after {:?}, complete={}", rest, t0.elapsed(), buf.complete());
        assert!(buf.complete());
    }
}
