//! ВКонтакте (VK Музыка): вход через VK ID по QR-коду (как в Meridius: сессионные
//! cookie VK ID + обмен web_token на access_token, обновление раз в 5 минут),
//! API аудиозаписей, лайки, плейлисты. Формат id трека:
//! `vk:{owner_id}_{audio_id}` (плюс `_{access_key}`, если VK его прислал),
//! плейлиста — `vkpl:{owner_id}:{id}[:{access_key}]`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::header::{COOKIE, LOCATION, SET_COOKIE};
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{Named, Res, Track};
use crate::sc::ScPlaylist;

const API_VERSION: &str = "5.258";
const API_BASE: &str = "https://api.vk.ru/method/";
/// Старый официальный Андроид-клиент (как у Meridius): с ним токен web_token работает.
const ANDROID_UA: &str =
    "VKAndroidApp/9.2.0-24200 (Android 11; SDK 30; arm64-v8a; Xiaomi M2003J15SC; ru; 2340x1080)";
/// Веб-клиент для VK ID: страница входа, QR-вход, обмен web_token.
const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:143.0) Gecko/20100101 Firefox/143.0";
/// VK ID приложение, в котором генерируется QR-код.
const AUTH_APP_ID: &str = "7913379";
/// Приложение VK Музыки: обменивает cookie на access_token.
const WEB_TOKEN_APP_ID: &str = "6287487";
const AUTH_PAGE: &str = "https://id.vk.ru/auth";
const WEB_TOKEN_URL: &str = "https://login.vk.ru/?act=web_token";
const CONNECT_AUTH_URL: &str = "https://login.vk.ru/?act=connect_code_auth";
/// base64 от {"name":"qr_auth","token":"qr_auth_scanned","entry":{"source":"main","screen":"start"}}
const QR_ACTION_B64: &str = "eyJuYW1lIjoicXJfYXV0aCIsInRva2VuIjoicXJfYXV0aF9zY2FubmVkIiwiZW50cnkiOnsic291cmNlIjoibWFpbiIsInNjcmVlbiI6InN0YXJ0In19";
/// base64 от https://vk.ru/ (redirect_uri / поле to в connect_code_auth)
const REDIRECT_TO_B64: &str = "aHR0cHM6Ly92ay5ydS8=";
const AUTH_HEADERS: [(&str, &str); 3] = [
    ("Priority", "u=1, i"),
    ("Origin", "https://id.vk.ru"),
    ("Referer", "https://id.vk.ru/"),
];
/// access_token от web_token обновляем по cookie раз в 5 минут (как Meridius).
const TOKEN_REFRESH_SECS: u64 = 300;

/// Срок жизни ссылки на аудио: VK выдаёт её с запасом в несколько часов.
pub(crate) const URL_TTL: Duration = Duration::from_secs(3 * 3600);

fn web_client() -> &'static reqwest::blocking::Client {
    static C: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(WEB_UA)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new())
    })
}

fn api_client() -> &'static reqwest::blocking::Client {
    static C: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(5))
            .user_agent(ANDROID_UA)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new())
    })
}

/// Клиент для скачивания аудио/HLS со ссылок VK (тот же User-Agent, что у API).
pub(crate) fn http_client() -> &'static reqwest::blocking::Client {
    static C: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .user_agent(ANDROID_UA)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new())
    })
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Файл сессии: %APPDATA%\music-rust\vk.json
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct VkFile {
    #[serde(default)]
    token: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    avatar: String,
    /// Cookie-сессия VK ID (`name=value; …`): по ней web_token обновляется без входа.
    #[serde(default)]
    cookies: String,
    /// Когда получен token (unix-секунды).
    #[serde(default)]
    token_at: u64,
}

fn store_path() -> PathBuf {
    crate::config::dir().join("vk.json")
}

fn load_file() -> VkFile {
    std::fs::read_to_string(store_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_file(file: &VkFile) {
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

/// shortcut: токен и cookie лежат в vk.json открытым текстом — как и у SoundCloud
/// (sc.json); для защиты от других программ под тем же пользователем перевести на crate::secret::seal.
fn store() -> &'static Mutex<VkFile> {
    static S: OnceLock<Mutex<VkFile>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(load_file()))
}

fn snapshot() -> VkFile {
    store().lock().unwrap().clone()
}

pub fn is_logged_in() -> bool {
    !store().lock().unwrap().token.is_empty()
}

/// Профиль для интерфейса (без сети — сохраняется при входе).
#[derive(Clone, Debug, Default)]
pub struct VkUser {
    pub id: String,
    pub name: String,
    pub avatar: String,
}

pub fn user() -> VkUser {
    let f = snapshot();
    VkUser {
        name: if f.name.is_empty() { "ВКонтакте".to_string() } else { f.name },
        avatar: f.avatar,
        id: f.user_id,
    }
}

// ---------------------------------------------------------------------------
// Cookie-банка (лёгкая замена tough-cookie из Meridius: только name=value)
// ---------------------------------------------------------------------------

fn cookie_pairs(jar: &str) -> Vec<(String, String)> {
    jar.split(';')
        .filter_map(|p| p.trim().split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .filter(|(k, _)| !k.is_empty())
        .collect()
}

fn cookie_header(jar: &str) -> String {
    cookie_pairs(jar).into_iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ")
}

/// shortcut: cookie хранятся по имени без домена/пути; у VK имена уникальны между
/// id.vk.ru/login.vk.ru/api.vk.ru — при появлении конфликта хранить (домен, путь, имя).
fn set_cookie(jar: &mut String, header: &str) {
    let Some(first) = header.split(';').next() else { return };
    let Some((name, value)) = first.split_once('=') else { return };
    let name = name.trim();
    if name.is_empty() {
        return;
    }
    let lower = header.to_ascii_lowercase();
    let expired = lower.contains("max-age=0")
        || lower.contains("expires=thu, 01 jan 1970")
        || lower.contains("expires=fri, 01 jan 1970")
        || value.trim() == "DELETED";
    let mut pairs = cookie_pairs(jar);
    if expired {
        pairs.retain(|(k, _)| k != name);
    } else if let Some(p) = pairs.iter_mut().find(|(k, _)| k == name) {
        p.1 = value.trim().to_string();
    } else {
        pairs.push((name.to_string(), value.trim().to_string()));
    }
    *jar = pairs.into_iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ");
}

fn merge_cookies(jar: &mut String, resp: &reqwest::blocking::Response) {
    for v in resp.headers().get_all(SET_COOKIE).iter() {
        if let Ok(s) = v.to_str() {
            set_cookie(jar, s);
        }
    }
}

// ---------------------------------------------------------------------------
// Веб-запросы VK ID
// ---------------------------------------------------------------------------

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn random_letters(len: usize) -> String {
    static SEED: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    let mut s = now_secs().wrapping_mul(0x2545_F491_4F6C_DD1D) ^ SEED.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    (0..len)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (b'a' + (s % 26) as u8) as char
        })
        .collect()
}

fn parse_json(text: &str) -> Res<Value> {
    let t = text.trim_start();
    let t = t.strip_prefix("<!--").unwrap_or(t).trim_start();
    serde_json::from_str(t).map_err(|_| format!("ВКонтакте: неожиданный ответ сервера ({} байт)", text.len()))
}

/// Ошибка в ответе VK ID (`error`-объект или `{type:"error"}` у connect_code_auth).
fn vk_error(v: &Value) -> Option<String> {
    if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
        let msg = e["error_msg"]
            .as_str()
            .or_else(|| e["error_info"].as_str())
            .or_else(|| e["message"].as_str())
            .or_else(|| e["error_description"].as_str())
            .or_else(|| e.as_str())
            .unwrap_or("ошибка входа");
        if msg == "qr_expired" {
            return Some("ВКонтакте: QR-код устарел — нажмите «Войти» для нового".to_string());
        }
        return Some(format!("ВКонтакте: {msg}"));
    }
    if v.get("type").and_then(Value::as_str) == Some("error") {
        let msg = v["error_info"]
            .as_str()
            .or_else(|| v["error_description"].as_str())
            .or_else(|| v["error_msg"].as_str())
            .or_else(|| v["data"]["error_description"].as_str())
            .or_else(|| v["data"]["error"].as_str())
            .unwrap_or("ошибка входа");
        return Some(format!("ВКонтакте: {msg}"));
    }
    None
}

/// Веб-запрос с cookie-банкой. `follow` — вручную идти по 301/302/303/307/308,
/// сохраняя метод POST и тело (как Meridius при переходе по next_step_url).
fn web_request(
    method: Method,
    url: &str,
    form: Option<&[(&str, &str)]>,
    extra: &[(&str, &str)],
    jar: &mut String,
    follow: bool,
) -> Res<(u16, String)> {
    let mut cur = url.to_string();
    for _ in 0..10 {
        let mut req = web_client().request(method.clone(), &cur);
        let cookie = cookie_header(jar);
        if !cookie.is_empty() {
            req = req.header(COOKIE, cookie);
        }
        for (k, v) in extra {
            req = req.header(*k, *v);
        }
        if method == Method::POST {
            req = req.form(form.unwrap_or(&[]));
        }
        let resp = req.send().map_err(|e| format!("ВКонтакте: сеть недоступна ({e})"))?;
        merge_cookies(jar, &resp);
        let status = resp.status().as_u16();
        if follow && matches!(status, 301 | 302 | 303 | 307 | 308) {
            let loc = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()).map(String::from);
            if let Some(loc) = loc {
                cur = match Url::parse(&cur).and_then(|base| base.join(&loc)) {
                    Ok(u) => u.to_string(),
                    Err(_) => loc,
                };
                continue;
            }
        }
        let text = resp.text().map_err(|e| format!("ВКонтакте: ответ не прочитан ({e})"))?;
        return Ok((status, text));
    }
    Err("ВКонтакте: слишком много перенаправлений".into())
}

fn parse_window_init(html: &str) -> Res<Value> {
    let marker = "window.init = ";
    let idx = html.find(marker).ok_or_else(|| "ВКонтакте: страница входа изменилась (нет window.init)".to_string())?;
    let rest = &html[idx + marker.len()..];
    let end = rest
        .find(";\n")
        .or_else(|| rest.find(";\r"))
        .or_else(|| rest.find(";</script>"))
        .or_else(|| rest.find(';'))
        .ok_or_else(|| "ВКонтакте: не удалось разобрать window.init".to_string())?;
    parse_json(&rest[..end])
}

fn json_id(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Вход через VK ID (QR-код): getAuthCode → checkAuthCode → validateAuthCode (2FA)
// → connect_code_auth → next_step_url → web_token
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct PendingAuth {
    gen: u64,
    uuid: String,
    anon: String,
    host_app_id: String,
    auth_hash: String,
    expires_at: u64,
    jar: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginPoll {
    Waiting,
    CodeRequired,
    Done,
}

static PENDING: Mutex<Option<PendingAuth>> = Mutex::new(None);
static LOGIN_GEN: AtomicU64 = AtomicU64::new(1);
static CODE_SLOT: Mutex<Option<(u64, String)>> = Mutex::new(None);
static CODE_CV: Condvar = Condvar::new();

/// Остановить текущее ожидание входа (например, при уходе со страницы входа).
pub fn cancel_login() {
    LOGIN_GEN.fetch_add(1, Ordering::Relaxed);
    *PENDING.lock().unwrap() = None;
    *CODE_SLOT.lock().unwrap() = None;
    CODE_CV.notify_all();
}

pub fn is_pending(gen: u64) -> bool {
    PENDING.lock().unwrap().as_ref().is_some_and(|p| p.gen == gen)
}

/// Передать введённый код подтверждения (2FA) фоновому потоку входа.
pub fn submit_code(gen: u64, code: &str) {
    let code: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    if code.is_empty() {
        return;
    }
    *CODE_SLOT.lock().unwrap() = Some((gen, code));
    CODE_CV.notify_all();
}

/// Передать код для текущего ожидающего входа (без знания generation).
pub fn submit_code_current(code: &str) -> bool {
    let gen = match PENDING.lock().unwrap().as_ref() {
        Some(p) => p.gen,
        None => return false,
    };
    submit_code(gen, code);
    true
}

/// Ждать код подтверждения (или отмену) до `timeout`.
pub fn wait_code(gen: u64, timeout: Duration) -> Option<String> {
    let deadline = Instant::now() + timeout;
    let mut g = CODE_SLOT.lock().unwrap();
    loop {
        if let Some((slot_gen, code)) = g.as_ref() {
            if *slot_gen == gen {
                let code = code.clone();
                *g = None;
                return Some(code);
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let (ng, _) = CODE_CV.wait_timeout(g, deadline - now).unwrap();
        g = ng;
    }
}

/// Начать вход: открыть страницу VK ID, получить auth_url для QR-кода.
/// Возвращает (generation, auth_url). Блокирующий — вызывать из фонового потока.
pub fn begin_login() -> Res<(u64, String)> {
    cancel_login();
    let gen = LOGIN_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    let mut jar = String::new();
    let uuid = random_letters(6);
    let page = format!(
        "{AUTH_PAGE}?action={}&scheme=dark&is_redesigned=1&response_type=silent_token&v=1.3.0&redirect_uri={}&uuid={uuid}&app_id={AUTH_APP_ID}",
        percent_encode(QR_ACTION_B64),
        percent_encode("https://vk.ru/"),
    );
    let (status, html) = web_request(Method::GET, &page, None, &[("priority", "u=0, i")], &mut jar, false)?;
    if status != 200 {
        return Err(format!("ВКонтакте: страница входа ответила {status}"));
    }
    let init = parse_window_init(&html)?;
    let auth = &init["auth"];
    let host_app_id = json_id(&auth["host_app_id"]).ok_or_else(|| "ВКонтакте: нет host_app_id на странице входа".to_string())?;
    let anon = auth["anonymous_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "ВКонтакте: нет anonymous_token на странице входа".to_string())?
        .to_string();
    let code_url = format!("{API_BASE}auth.getAuthCode?v={API_VERSION}&client_id={host_app_id}");
    let (_, text) = web_request(
        Method::POST,
        &code_url,
        Some(&[
            ("device_name", "Windows NT 10.0; Win64; x64"),
            ("auth_code_flow", "0"),
            ("verification_hash", ""),
            ("force_regenerate", "0"),
            ("anonymous_token", &anon),
            ("is_switcher_flow", ""),
            ("access_token", ""),
        ]),
        &AUTH_HEADERS,
        &mut jar,
        false,
    )?;
    let v = parse_json(&text)?;
    if let Some(e) = vk_error(&v) {
        return Err(e);
    }
    let r = &v["response"];
    let auth_hash = r["auth_hash"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "ВКонтакте: сервер не выдал auth_hash — нажмите «Войти» ещё раз".to_string())?
        .to_string();
    let auth_url = r["auth_url"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "ВКонтакте: сервер не выдал ссылку для QR-кода".to_string())?
        .to_string();
    let now = now_secs();
    let raw_exp = r["expires_in"].as_u64().unwrap_or(300);
    // VK присылает абсолютное unix-время; на всякий случай понимаем и относительное.
    let expires_at = if raw_exp > now { raw_exp } else { now + raw_exp.max(60) };
    if LOGIN_GEN.load(Ordering::Relaxed) != gen {
        return Err("ВКонтакте: вход отменён".into());
    }
    *PENDING.lock().unwrap() = Some(PendingAuth { gen, uuid, anon, host_app_id, auth_hash, expires_at, jar });
    crate::config::log(format!("ВКонтакте: QR-код для входа получен (gen={gen})"));
    Ok((gen, auth_url))
}

/// Один шаг ожидания: checkAuthCode; при status 2 завершает вход (connect_code_auth → web_token).
pub fn poll_login(gen: u64) -> Res<LoginPoll> {
    let (pending, mut jar) = {
        let p = PENDING.lock().unwrap();
        let Some(p) = p.as_ref().filter(|p| p.gen == gen) else {
            return Err("ВКонтакте: ожидание входа остановлено".into());
        };
        (p.clone(), p.jar.clone())
    };
    if now_secs() > pending.expires_at {
        cancel_login();
        return Err("ВКонтакте: QR-код устарел — нажмите «Войти» для нового".into());
    }
    let url = format!("{API_BASE}auth.checkAuthCode?v={API_VERSION}&client_id={}", pending.host_app_id);
    let (_, text) = web_request(
        Method::POST,
        &url,
        Some(&[
            ("auth_hash", &pending.auth_hash),
            ("web_auth", "1"),
            ("anonymous_token", &pending.anon),
            ("access_token", ""),
        ]),
        &AUTH_HEADERS,
        &mut jar,
        false,
    )?;
    {
        let mut p = PENDING.lock().unwrap();
        if let Some(p) = p.as_mut().filter(|p| p.gen == gen) {
            p.jar = jar.clone();
        }
    }
    let v = parse_json(&text)?;
    if let Some(e) = vk_error(&v) {
        return Err(e);
    }
    let r = &v["response"];
    match r["status"].as_i64().unwrap_or(-1) {
        0 => Ok(LoginPoll::Waiting),
        5 => Ok(LoginPoll::CodeRequired),
        2 => {
            let super_token = r["super_app_token"].as_str().unwrap_or("");
            finish_login(gen, &pending, &jar, super_token)?;
            Ok(LoginPoll::Done)
        }
        other => {
            crate::config::log(format!("ВКонтакте: неизвестный статус QR-входа {other}"));
            Ok(LoginPoll::Waiting)
        }
    }
}

/// Проверить код подтверждения (2FA). После успеха нужно ещё раз вызвать `poll_login`.
pub fn validate_code(gen: u64, code: &str) -> Res<()> {
    let code: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    if code.len() < 4 {
        return Err("ВКонтакте: введите код подтверждения из приложения".into());
    }
    let (pending, mut jar) = {
        let p = PENDING.lock().unwrap();
        let Some(p) = p.as_ref().filter(|p| p.gen == gen) else {
            return Err("ВКонтакте: ожидание входа остановлено".into());
        };
        (p.clone(), p.jar.clone())
    };
    let url = format!("{API_BASE}auth.validateAuthCode?v={API_VERSION}&client_id={}", pending.host_app_id);
    let (_, text) = web_request(
        Method::POST,
        &url,
        Some(&[("auth_hash", &pending.auth_hash), ("validation_code", &code), ("access_token", &pending.anon)]),
        &AUTH_HEADERS,
        &mut jar,
        false,
    )?;
    {
        let mut p = PENDING.lock().unwrap();
        if let Some(p) = p.as_mut().filter(|p| p.gen == gen) {
            p.jar = jar;
        }
    }
    let v = parse_json(&text)?;
    if let Some(e) = vk_error(&v) {
        return Err(e);
    }
    let status = v["response"]["status"].as_i64().unwrap_or(-1);
    if status == 0 || status == 2 {
        Ok(())
    } else {
        Err("ВКонтакте: неверный код подтверждения".into())
    }
}

/// Первое строковое значение по ключу в любом месте JSON-дерева.
fn find_key_str(v: &Value, key: &str) -> Option<String> {
    match v {
        Value::Object(m) => {
            if let Some(s) = m.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                return Some(s.to_string());
            }
            m.values().find_map(|x| find_key_str(x, key))
        }
        Value::Array(a) => a.iter().find_map(|x| find_key_str(x, key)),
        _ => None,
    }
}

fn finish_login(gen: u64, pending: &PendingAuth, jar: &str, super_token: &str) -> Res<()> {
    {
        let mut p = PENDING.lock().unwrap();
        match p.as_ref() {
            Some(cur) if cur.gen == gen => *p = None,
            _ => return Err("ВКонтакте: ожидание входа остановлено".into()),
        }
    }
    if super_token.is_empty() {
        return Err("ВКонтакте: сервер не выдал токен подтверждения".into());
    }
    let mut jar = jar.to_string();
    let (cstatus, text) = web_request(
        Method::POST,
        CONNECT_AUTH_URL,
        Some(&[
            ("token", super_token),
            ("uuid", &pending.uuid),
            ("app_id", &pending.host_app_id),
            ("flow_start_state", ""),
            ("is_external_carousel", ""),
            ("oauth_version", ""),
            ("sid", ""),
            ("oauth_force_hash", "0"),
            ("is_registration", "0"),
            ("oauth_response_type", "silent_token"),
            ("vkid_oauth_hash", ""),
            ("is_oauth_migrated_flow", "0"),
            ("oauth_state", ""),
            ("to", REDIRECT_TO_B64),
            ("version", "1"),
        ]),
        &AUTH_HEADERS,
        &mut jar,
        false,
    )?;
    let v = parse_json(&text)?;
    // Ответ connect_code_auth: {type:"okay", data:{...}}; путь может быть относительным,
    // а в новых ответах токен приходит сразу (response_type:"auth_token").
    crate::config::log(format!(
        "ВКонтакте: connect_code_auth [{cstatus}] → {}",
        text.chars().take(3000).collect::<String>().replace(['\r', '\n'], " ")
    ));
    if let Some(e) = vk_error(&v) {
        return Err(e);
    }
    let mut token = String::new();
    let raw = v["data"]["next_step_url"].as_str().unwrap_or("");
    if !raw.is_empty() {
        let next_url = if raw.starts_with("http") {
            raw.to_string()
        } else if raw.starts_with("//") {
            format!("https:{raw}")
        } else if raw.starts_with('/') {
            format!("https://vk.ru{raw}")
        } else {
            format!("https://vk.ru/{raw}")
        };
        let (status, _) = web_request(Method::POST, &next_url, None, &[], &mut jar, true)?;
        if !(200..400).contains(&status) {
            return Err(format!("ВКонтакте: подтверждение входа ответило {status}"));
        }
        let (_, text) = web_request(
            Method::POST,
            WEB_TOKEN_URL,
            Some(&[("version", "1"), ("app_id", WEB_TOKEN_APP_ID)]),
            &AUTH_HEADERS,
            &mut jar,
            false,
        )?;
        crate::config::log(format!(
            "ВКонтакте: web_token → {}",
            text.chars().take(1000).collect::<String>().replace(['\r', '\n'], " ")
        ));
        let w = parse_json(&text)?;
        if let Some(e) = vk_error(&w) {
            return Err(e);
        }
        token = find_key_str(&w, "access_token").unwrap_or_default();
    }
    if token.is_empty() {
        token = find_key_str(&v["data"], "access_token").unwrap_or_default();
    }
    if token.is_empty() {
        return Err("ВКонтакте: сервер не выдал access_token после подтверждения входа".to_string());
    }
    let (name, avatar, uid) = profile(&token)?;
    if uid.is_empty() {
        return Err("ВКонтакте: профиль не вернул id — войдите заново".to_string());
    }
    let file = VkFile { token, user_id: uid, name, avatar, cookies: jar, token_at: now_secs() };
    crate::config::log(format!("ВКонтакте: вход выполнен через VK ID, user_id={}", file.user_id));
    *store().lock().unwrap() = file.clone();
    save_file(&file);
    url_cache().lock().unwrap().clear();
    *CODE_SLOT.lock().unwrap() = None;
    Ok(())
}

/// Обновить access_token по сохранённым cookie VK ID (web_token).
fn refresh_token(force: bool) -> Res<()> {
    static REFRESH: Mutex<()> = Mutex::new(());
    let _guard = REFRESH.lock().unwrap();
    let f = snapshot();
    if f.token.is_empty() || f.cookies.is_empty() {
        return Ok(());
    }
    if !force && f.token_at != 0 && now_secs().saturating_sub(f.token_at) < TOKEN_REFRESH_SECS {
        return Ok(());
    }
    let mut jar = f.cookies.clone();
    let (_, text) = web_request(
        Method::POST,
        WEB_TOKEN_URL,
        Some(&[("version", "1"), ("app_id", WEB_TOKEN_APP_ID)]),
        &AUTH_HEADERS,
        &mut jar,
        false,
    )?;
    let v = parse_json(&text)?;
    if let Some(e) = vk_error(&v) {
        return Err(e);
    }
    let token = v["data"]["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "ВКонтакте: сервер не обновил токен — войдите заново".to_string())?
        .to_string();
    {
        let mut s = store().lock().unwrap();
        s.token = token;
        s.cookies = jar;
        s.token_at = now_secs();
        save_file(&s);
    }
    Ok(())
}

pub fn logout() {
    cancel_login();
    let file = VkFile::default();
    *store().lock().unwrap() = file.clone();
    save_file(&file);
    url_cache().lock().unwrap().clear();
}

// ---------------------------------------------------------------------------
// API аудиозаписей
// ---------------------------------------------------------------------------

fn describe_error(code: i64, msg: &str) -> String {
    match code {
        5 => "ВКонтакте: сессия истекла — войдите заново".to_string(),
        6 | 9 => "ВКонтакте: слишком много запросов — подождите немного".to_string(),
        15 | 201 => format!("ВКонтакте: нет доступа к аудио ({msg}) — войдите заново"),
        3 => "ВКонтакте: метод недоступен для этого токена".to_string(),
        _ => format!("ВКонтакте: {msg} (код {code})"),
    }
}

fn parse_response(text: &str) -> Res<Value> {
    let v: Value = serde_json::from_str(text).map_err(|_| format!("ВКонтакте: неожиданный ответ сервера ({} байт)", text.len()))?;
    if let Some(e) = v.get("error") {
        let code = e["error_code"].as_i64().unwrap_or(0);
        let msg = e["error_msg"].as_str().unwrap_or("ошибка");
        if let Some(ban) = e.get("ban_info").filter(|b| b.is_object()) {
            let name = ban["member_name"].as_str().unwrap_or("").trim();
            let bmsg = ban["message"].as_str().unwrap_or("доступ к странице ограничен");
            return Err(if name.is_empty() {
                format!("ВКонтакте: {bmsg} — разблокируйте страницу на vk.com и войдите заново")
            } else {
                format!("ВКонтакте: {bmsg} ({name}) — разблокируйте страницу на vk.com и войдите заново")
            });
        }
        return Err(describe_error(code, msg));
    }
    if v.get("response").and_then(Value::as_object).is_none() {
        if let Some(e) = v.get("execute_errors").and_then(Value::as_array).and_then(|a| a.first()) {
            let code = e["error_code"].as_i64().unwrap_or(0);
            let msg = e["error_msg"].as_str().unwrap_or("ошибка");
            return Err(describe_error(code, msg));
        }
    }
    Ok(v)
}

fn api_with(token: &str, method: &str, params: &[(&str, &str)]) -> Res<Value> {
    let mut form: Vec<(&str, &str)> = vec![("v", API_VERSION), ("lang", "ru"), ("access_token", token)];
    form.extend_from_slice(params);
    let resp = api_client()
        .post(format!("{API_BASE}{method}"))
        .form(&form)
        .send()
        .map_err(|e| format!("ВКонтакте: сеть недоступна ({e})"))?;
    let text = resp.text().map_err(|e| format!("ВКонтакте: ответ не прочитан ({e})"))?;
    parse_response(&text)
}

fn api_call(method: &str, params: &[(&str, &str)]) -> Res<Value> {
    let f = snapshot();
    if f.token.is_empty() {
        return Err("ВКонтакте: войдите в аккаунт (Настройки → ВКонтакте)".into());
    }
    if f.token_at != 0 && now_secs().saturating_sub(f.token_at) >= TOKEN_REFRESH_SECS {
        if let Err(e) = refresh_token(false) {
            crate::config::log(format!("ВКонтакте: обновление токена не удалось: {e}"));
        }
    }
    let f = snapshot();
    match api_with(&f.token, method, params) {
        Err(e) if (e.contains("сессия истекла") || e.contains("нет доступа к аудио")) && !f.cookies.is_empty() => {
            refresh_token(true)?;
            let f = snapshot();
            api_with(&f.token, method, params)
        }
        other => other,
    }
}

fn response(v: &Value) -> &Value {
    v.get("response").unwrap_or(&Value::Null)
}

fn items(v: &Value) -> Vec<Value> {
    let r = response(v);
    if let Some(a) = r.as_array() {
        return a.to_vec();
    }
    r.get("items").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn profile(token: &str) -> Res<(String, String, String)> {
    let v = api_with(token, "users.get", &[("fields", "photo_100,photo_200")])?;
    let u = items(&v).into_iter().next().ok_or_else(|| "ВКонтакте: профиль не получен".to_string())?;
    let name = format!(
        "{} {}",
        u["first_name"].as_str().unwrap_or("").trim(),
        u["last_name"].as_str().unwrap_or("").trim()
    )
    .trim()
    .to_string();
    let avatar = ["photo_200", "photo_100", "photo_max"]
        .iter()
        .find_map(|f| u[*f].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_string();
    let id = u["id"].as_i64().map(|n| n.to_string()).unwrap_or_default();
    Ok((name, avatar, id))
}

// ---------------------------------------------------------------------------
// Кэш ссылок на аудио и запросы API
// ---------------------------------------------------------------------------

fn url_cache() -> &'static Mutex<HashMap<String, (String, Instant)>> {
    static C: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Ссылка на аудио по id трека (`vk:{owner}_{id}[_{access_key}]`). `refresh` — заново
/// спросить у VK (ссылки живут несколько часов; при 403 плеер просит обновить).
pub(crate) fn audio_url(track_id: &str, refresh: bool) -> Res<String> {
    let tid = if track_id.starts_with("vk:") { track_id.to_string() } else { format!("vk:{track_id}") };
    if !refresh {
        if let Some((url, at)) = url_cache().lock().unwrap().get(&tid) {
            if at.elapsed() < URL_TTL && !url.is_empty() {
                return Ok(url.clone());
            }
        }
    }
    let bare = tid.trim_start_matches("vk:");
    let v = api_call("audio.getById", &[("audios", bare)])?;
    let item = items(&v).into_iter().next().ok_or_else(|| "ВКонтакте: трек недоступен или удалён".to_string())?;
    let url = item["url"].as_str().unwrap_or_default().to_string();
    if url.is_empty() {
        return Err("ВКонтакте: сервер не отдал ссылку на трек (возможно, нужна подписка или трек закрыт)".into());
    }
    url_cache().lock().unwrap().insert(tid, (url.clone(), Instant::now()));
    Ok(url)
}

// ---------------------------------------------------------------------------
// Треки и плейлисты
// ---------------------------------------------------------------------------

/// Обложка аудио/плейлиста: `album.thumb`/`thumb`/`photo` в разных размерах (новые версии API
/// добавляют photo_150/450/1350), затем `album.image`/`image` (массив {url,width,height}):
/// у части треков `album.thumb` пуст, а картинка лежит только в `image`.
fn cover_from(v: &Value) -> String {
    const KEYS: [&str; 10] = ["photo_600", "photo_1200", "photo_900", "photo_450", "photo_300", "photo_1350", "photo_150", "photo_200", "photo_100", "photo_50"];
    let album = &v["album"];
    for holder in [&album["thumb"], &v["thumb"], &v["photo"]] {
        if let Some(s) = KEYS.iter().find_map(|k| holder[*k].as_str().filter(|s| !s.is_empty())) {
            return s.to_string();
        }
        if let Some(s) = holder.as_str().filter(|s| s.starts_with("http")) {
            return s.to_string();
        }
    }
    for list in [&album["image"], &v["image"], &album["images"], &v["images"]] {
        if let Some(arr) = list.as_array() {
            if let Some(s) = arr.iter().rev().filter_map(|i| i["url"].as_str().filter(|s| !s.is_empty())).next() {
                return s.to_string();
            }
        }
    }
    String::new()
}

/// Кэш фото исполнителей: ключ — id (`42` — пользователь, `-42` — сообщество),
/// значение — url фото или `""` (спрашивали, фото нет).
fn cover_cache() -> &'static Mutex<HashMap<String, String>> {
    static C: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cached_cover(key: &str) -> Option<String> {
    cover_cache().lock().unwrap().get(key).filter(|s| !s.is_empty()).cloned()
}

fn value_id(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let s = s.trim();
            if s.is_empty() { None } else { Some(s.to_string()) }
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// id исполнителя из аудио-записи VK: `main_artists[0].id` или `performer_id`.
fn performer_key(v: &Value) -> Option<String> {
    let from_list = v["main_artists"].as_array().and_then(|a| a.first()).and_then(|a| value_id(&a["id"]));
    let raw = from_list.or_else(|| value_id(&v["performer_id"]))?;
    let id: i64 = raw.parse().ok()?;
    if id == 0 { None } else { Some(id.to_string()) }
}

fn photo_field(v: &Value) -> String {
    ["photo_400", "photo_400_orig", "photo_200", "photo_200_orig", "photo_max", "photo_100", "photo_50"]
        .iter()
        .find_map(|k| v[*k].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_string()
}

/// `groups.getById` отдаёт массив (старый формат), `{"groups": [...]}` или `{"items": [...]}`.
fn groups_items(v: &Value) -> Vec<Value> {
    let r = response(v);
    if let Some(a) = r.as_array() {
        return a.to_vec();
    }
    ["groups", "items"]
        .iter()
        .find_map(|k| r.get(*k).and_then(Value::as_array).cloned())
        .unwrap_or_default()
}

/// Догружает фото исполнителей одним запросом на пользователей и одним на сообщества.
/// Ошибки сети только логируются: треки остаются без обложек (в UI — заглушка).
fn fetch_covers(keys: &[String]) {
    let mut users: Vec<String> = Vec::new();
    let mut groups: Vec<String> = Vec::new();
    {
        let cache = cover_cache().lock().unwrap();
        for k in keys {
            if cache.contains_key(k) || users.iter().any(|u| u == k) || groups.iter().any(|g| g == k) {
                continue;
            }
            if k.starts_with('-') {
                groups.push(k.clone());
            } else {
                users.push(k.clone());
            }
            if users.len() + groups.len() >= 50 {
                break;
            }
        }
    }
    if !users.is_empty() {
        let ids = users.iter().map(|k| k.trim_start_matches('+')).collect::<Vec<_>>().join(",");
        match api_call("users.get", &[("user_ids", &ids), ("fields", "photo_400,photo_200,photo_100,photo_max")]) {
            Ok(v) => {
                let mut found: HashMap<String, String> = HashMap::new();
                for u in items(&v) {
                    if let Some(id) = value_id(&u["id"]) {
                        found.insert(id, photo_field(&u));
                    }
                }
                let mut cache = cover_cache().lock().unwrap();
                for k in &users {
                    let id = k.trim_start_matches('+');
                    // Не запоминаем навсегда пустой ответ: страница могла не попасть в ответ
                    // (бан/удалена/лимит) — попробуем при следующем показе, а не «фото нет».
                    if let Some(url) = found.get(id) {
                        cache.insert(k.clone(), url.clone());
                    }
                }
            }
            Err(e) => crate::config::log(format!("ВКонтакте: фото исполнителей не получены: {e}")),
        }
    }
    if !groups.is_empty() {
        let ids = groups.iter().map(|k| k.trim_start_matches('-')).collect::<Vec<_>>().join(",");
        match api_call("groups.getById", &[("group_id", &ids), ("fields", "photo_400,photo_200,photo_100,photo_max")]) {
            Ok(v) => {
                let mut found: HashMap<String, String> = HashMap::new();
                for g in groups_items(&v) {
                    if let Some(id) = value_id(&g["id"]) {
                        let id = id.trim_start_matches('-').to_string();
                        found.insert(format!("-{id}"), photo_field(&g));
                    }
                }
                let mut cache = cover_cache().lock().unwrap();
                for k in &groups {
                    if let Some(url) = found.get(k) {
                        cache.insert(k.clone(), url.clone());
                    }
                }
            }
            Err(e) => crate::config::log(format!("ВКонтакте: фото сообществ не получены: {e}")),
        }
    }
}

fn parse_audio(v: &Value) -> Option<(Track, Option<String>)> {
    let id = v["id"].as_i64()?;
    let owner = v["owner_id"].as_i64()?;
    let key = format!("{owner}_{id}");
    let tid = match v["access_key"].as_str().filter(|s| !s.is_empty()) {
        Some(ak) => format!("vk:{key}_{ak}"),
        None => format!("vk:{key}"),
    };
    let url = v["url"].as_str().unwrap_or("");
    if !url.is_empty() {
        url_cache().lock().unwrap().insert(tid.clone(), (url.to_string(), Instant::now()));
    }
    let title = v["title"].as_str().unwrap_or("Без названия").trim().to_string();
    let artist = v["artist"].as_str().unwrap_or("").trim().to_string();
    let duration_ms = v["duration"].as_u64().unwrap_or(0).saturating_mul(1000);
    let mut artist_list: Vec<Named> = Vec::new();
    if let Some(arr) = v["main_artists"].as_array() {
        for a in arr {
            let aid = match &a["id"] {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            };
            let name = a["name"].as_str().unwrap_or("").trim().to_string();
            if !name.is_empty() {
                artist_list.push(Named { id: aid, name });
            }
        }
    }
    let artists = if artist.is_empty() {
        artist_list.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ")
    } else {
        artist.clone()
    };
    if artist_list.is_empty() && !artists.is_empty() {
        artist_list.push(Named { id: String::new(), name: artists.clone() });
    }
    let mut cover = cover_from(v);
    let pkey = performer_key(v);
    if cover.is_empty() {
        if let Some(url) = pkey.as_deref().and_then(cached_cover) {
            cover = url;
        }
    }
    let album_id = v["album"]["id"].as_i64().map(|n| format!("{}_{}", v["album"]["owner_id"].as_i64().unwrap_or(owner), n));
    let album_title = v["album"]["title"].as_str().unwrap_or("").to_string();
    let explicit = v["is_explicit"].as_bool().unwrap_or(false) || v["explicit"].as_bool().unwrap_or(false);
    let lyrics = v["has_lyrics"].as_bool().unwrap_or(false) || v["lyrics_id"].as_i64().is_some_and(|x| x > 0);
    let track = Track {
        queue_index: None,
        revisiting: false,
        playlist_slot: None,
        user_requested: false,
        catalog_only: false,
        id: tid,
        album_id,
        title,
        version: String::new(),
        artists: if artists.is_empty() { "ВКонтакте".to_string() } else { artists },
        artist_list,
        duration_ms,
        cover: if cover.is_empty() { None } else { Some(cover) },
        wave_cutout: None,
        explicit,
        lyrics,
        color: None,
        album_title,
        year: None,
        position: None,
        batch_id: String::new(),
    };
    Some((track, pkey))
}

pub(crate) fn track_from_audio(v: &Value) -> Option<Track> {
    parse_audio(v).map(|(t, _)| t)
}

/// Разбирает список аудио и добирает обложки отсутствующих альбомов из фото исполнителей.
fn tracks_from_values(values: &[Value]) -> Vec<Track> {
    let mut parsed: Vec<(Track, Option<String>)> = values.iter().filter_map(parse_audio).collect();
    let keys: Vec<String> = parsed
        .iter()
        .filter(|(t, _)| t.cover.is_none())
        .filter_map(|(_, k)| k.clone())
        .collect();
    if !keys.is_empty() {
        fetch_covers(&keys);
        for (t, k) in parsed.iter_mut() {
            if t.cover.is_none() {
                if let Some(url) = k.as_deref().and_then(cached_cover) {
                    t.cover = Some(url);
                }
            }
        }
    }
    parsed.into_iter().map(|(t, _)| t).collect()
}

/// Глобальный поиск по аудио ВКонтакте.
pub fn search(text: &str) -> Res<Vec<Track>> {
    let q = text.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let v = api_call("audio.search", &[("q", q), ("count", "60"), ("offset", "0")])?;
    Ok(tracks_from_values(&items(&v)))
}

fn my_music_page(offset: usize) -> Res<(Vec<Track>, usize)> {
    let off = offset.to_string();
    let v = api_call("audio.get", &[("count", "200"), ("offset", &off)])?;
    let total = response(&v)["count"].as_u64().unwrap_or(0) as usize;
    let list = tracks_from_values(&items(&v));
    Ok((list, total))
}

/// «Моя музыка» — все треки пользователя (VK отдаёт по 200 за запрос, берём до 800).
pub fn my_music() -> Res<Vec<Track>> {
    let mut out: Vec<Track> = Vec::new();
    let mut offset = 0usize;
    for _ in 0..4 {
        let (page, total) = my_music_page(offset)?;
        let n = page.len();
        out.extend(page);
        offset += n;
        if n == 0 || offset >= total || out.len() >= 800 {
            break;
        }
    }
    Ok(out)
}

/// «Мне нравится» во ВКонтакте — это и есть «Моя музыка» (audio.add/audio.delete).
pub fn liked_tracks() -> Res<Vec<Track>> {
    my_music()
}

fn bare_parts(track_id: &str) -> Res<(String, String)> {
    let bare = track_id.strip_prefix("vk:").unwrap_or(track_id);
    let mut it = bare.splitn(3, '_');
    let owner = it.next().unwrap_or("");
    let id = it.next().unwrap_or("");
    if owner.is_empty() || id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
        return Err("ВКонтакте: непонятный id трека".into());
    }
    Ok((owner.to_string(), id.to_string()))
}

/// Добавить/убрать трек из «Моей музыки» (лайк ВКонтакте).
pub fn set_like(t: &Track, liked: bool) -> Res<()> {
    let (owner, id) = bare_parts(&t.id)?;
    let method = if liked { "audio.add" } else { "audio.delete" };
    api_call(method, &[("audio_id", &id), ("owner_id", &owner)])?;
    Ok(())
}

fn playlist_card_id(owner: &str, id: &str, access_key: &str) -> String {
    if access_key.is_empty() {
        format!("vkpl:{owner}:{id}")
    } else {
        format!("vkpl:{owner}:{id}:{access_key}")
    }
}

/// Плейлисты пользователя (первым — карточка «Моя музыка» с id `vk:my`).
pub fn playlists() -> Res<Vec<ScPlaylist>> {
    let f = snapshot();
    let me = user();
    let uid = if f.user_id.is_empty() { String::new() } else { f.user_id.clone() };
    let mut out: Vec<ScPlaylist> = Vec::new();
    // Количество треков «Моей музыки» — из ответа audio.get (одна страница из одного трека).
    let count = api_call("audio.get", &[("count", "1"), ("offset", "0")])
        .ok()
        .map(|v| response(&v)["count"].as_u64().unwrap_or(0))
        .unwrap_or(0);
    out.push(ScPlaylist {
        id: "vk:my".into(),
        title: "Моя музыка".into(),
        author: me.name.clone(),
        author_id: uid.clone(),
        track_count: count,
        duration_ms: 0,
        cover: String::new(),
        tracks: Vec::new(),
    });
    let params: Vec<(&str, &str)> = if uid.is_empty() {
        vec![("count", "50"), ("offset", "0")]
    } else {
        vec![("owner_id", &uid), ("count", "50"), ("offset", "0")]
    };
    let v = api_call("audio.getPlaylists", &params)?;
    for p in items(&v) {
        let owner = p["owner_id"].as_i64().map(|n| n.to_string()).unwrap_or_default();
        let Some(pid) = p["id"].as_i64() else { continue };
        let ak = p["access_key"].as_str().unwrap_or("");
        let cover = cover_from(&p);
        out.push(ScPlaylist {
            id: playlist_card_id(&owner, &pid.to_string(), ak),
            title: p["title"].as_str().unwrap_or("Плейлист").to_string(),
            author: me.name.clone(),
            author_id: owner,
            track_count: p["count"].as_u64().unwrap_or(0),
            duration_ms: 0,
            cover,
            tracks: Vec::new(),
        });
    }
    Ok(out)
}

/// Треки плейлиста по id карточки `vkpl:{owner}:{id}[:{access_key}]`.
pub fn playlist(card_id: &str) -> Res<ScPlaylist> {
    let rest = card_id.strip_prefix("vkpl:").ok_or_else(|| "ВКонтакте: непонятный id плейлиста".to_string())?;
    let mut parts = rest.splitn(3, ':');
    let owner = parts.next().unwrap_or("").to_string();
    let id = parts.next().unwrap_or("").to_string();
    let access_key = parts.next().unwrap_or("").to_string();
    if owner.is_empty() || id.is_empty() {
        return Err("ВКонтакте: непонятный id плейлиста".into());
    }
    let params: Vec<(&str, &str)> = if access_key.is_empty() {
        vec![
            ("owner_id", &owner),
            ("id", &id),
            ("audio_count", "200"),
            ("audio_offset", "0"),
            ("need_playlist", "1"),
            ("need_owner", "0"),
            ("func_v", "10"),
            ("count", "200"),
        ]
    } else {
        vec![
            ("owner_id", &owner),
            ("id", &id),
            ("access_key", &access_key),
            ("audio_count", "200"),
            ("audio_offset", "0"),
            ("need_playlist", "1"),
            ("need_owner", "0"),
            ("func_v", "10"),
            ("count", "200"),
        ]
    };
    let mut tracks: Vec<Track> = Vec::new();
    let mut title = String::new();
    let mut cover = String::new();
    let mut total = 0u64;
    let mut ok = false;
    if let Ok(v) = api_call("execute.getPlaylist", &params) {
        let r = response(&v);
        let audios = r["audios"].as_array().cloned().or_else(|| r["items"].as_array().cloned()).unwrap_or_default();
        tracks = tracks_from_values(&audios);
        title = r["playlist"]["title"].as_str().unwrap_or("").to_string();
        total = r["playlist"]["count"].as_u64().unwrap_or(tracks.len() as u64);
        cover = cover_from(&r["playlist"]);
        ok = !tracks.is_empty() || !title.is_empty();
    }
    if !ok {
        // Запасной путь: обычный audio.get по плейлисту.
        let v = api_call("audio.get", &[("owner_id", &owner), ("album_id", &id), ("count", "200"), ("offset", "0")])?;
        tracks = tracks_from_values(&items(&v));
        total = response(&v)["count"].as_u64().unwrap_or(tracks.len() as u64);
    }
    Ok(ScPlaylist {
        id: card_id.to_string(),
        title: if title.is_empty() { "Плейлист".into() } else { title },
        author: user().name,
        author_id: owner,
        track_count: total,
        duration_ms: 0,
        cover,
        tracks,
    })
}

fn parse_performer_id(s: &str) -> Option<i64> {
    let s = s.trim().trim_start_matches("vk:").trim_start_matches("id:").trim_start_matches("club").trim_start_matches("public");
    let n = s.trim().parse::<i64>().ok()?;
    if n == 0 { None } else { Some(n.abs()) }
}

fn is_group_ref(s: &str) -> bool {
    let s = s.trim().trim_start_matches("vk:");
    s.starts_with('-') || s.starts_with("club") || s.starts_with("public")
}

/// Владелец трека из `vk:{owner}_{id}[_{access_key}]`.
fn track_owner(t: &Track) -> Option<i64> {
    let bare = t.id.strip_prefix("vk:").unwrap_or(&t.id);
    bare.split('_').next()?.parse::<i64>().ok()
}

fn artist_matches(t: &Track, name: &str) -> bool {
    let n = name.trim().to_lowercase();
    if n.is_empty() {
        return true;
    }
    t.artists.to_lowercase().contains(&n) || t.artist_list.iter().any(|a| a.name.to_lowercase().contains(&n))
}

fn owner_matches(t: &Track, performer_id: Option<&str>) -> bool {
    let Some(abs) = performer_id.and_then(parse_performer_id) else { return false };
    track_owner(t).map(|o| o.abs() == abs).unwrap_or(false)
}

/// «Артист-сущность» ВКонтакте: id из `main_artists` вида `1764070356318018331` (64-битный).
/// Обычные id пользователей и сообществ — int32 (до ~2.1e9), и для них работает `audio.get(owner_id=…)`;
/// для артист-сущностей `audio.get` отвечает «no access to this group», поэтому треки ищем по имени.
fn is_artist_entity(s: &str) -> bool {
    // Id «артиста» ВКонтакте — 64-битные (snowflake, ~1.7e18); id сообществ/пользователей — обычные int32 (< 3e9).
    parse_performer_id(s).is_some_and(|n| n >= 1_000_000_000_000)
}

/// Совпадает ли один из исполнителей трека с id (`main_artists[].id` может быть со знаком `-` или с `vk:`).
fn artist_id_matches(t: &Track, performer_id: Option<&str>) -> bool {
    let Some(abs) = performer_id.and_then(parse_performer_id) else { return false };
    let want = abs.to_string();
    t.artist_list.iter().any(|a| {
        let v = a.id.trim().strip_prefix("vk:").unwrap_or(a.id.trim());
        v.trim_start_matches(['-', '+']) == want
    })
}

/// Треки исполнителя ВКонтакте: аудио со страницы исполнителя (если известен id) +
/// глобальный поиск по имени с фильтром по строке исполнителей или владельцу трека.
/// Ошибка одного из источников не роняет результат, если другой что-то вернул.
pub fn artist_tracks(name: &str, performer_id: Option<&str>) -> Res<Vec<Track>> {
    let q = name.trim();
    let pid = performer_id.map(str::trim).filter(|s| !s.is_empty());
    let mut out: Vec<Track> = Vec::new();
    let mut last_err: Option<String> = None;
    if let Some(pid_s) = pid.filter(|s| !is_artist_entity(s)) {
        if let Some(abs) = parse_performer_id(pid_s) {
            let oid = (-abs).to_string();
            match api_call("audio.get", &[("owner_id", &oid), ("count", "50"), ("offset", "0")]) {
                Ok(v) => {
                    last_err = None;
                    for t in tracks_from_values(&items(&v)) {
                        if !out.iter().any(|x| x.id == t.id) {
                            out.push(t);
                        }
                    }
                }
                Err(e) => {
                    crate::config::log(format!("ВКонтакте: аудио исполнителя {oid} недоступны: {e}"));
                    last_err = Some(e);
                }
            }
        }
    }
    if !q.is_empty() {
        match search(q) {
            Ok(found) => {
                last_err = None;
                for t in found {
                    if (artist_matches(&t, q) || owner_matches(&t, pid) || artist_id_matches(&t, pid)) && !out.iter().any(|x| x.id == t.id) {
                        out.push(t);
                    }
                }
            }
            Err(e) => {
                crate::config::log(format!("ВКонтакте: поиск исполнителя «{q}» не удался: {e}"));
                last_err = Some(e);
            }
        }
    }
    if out.is_empty() {
        if let Some(e) = last_err {
            return Err(e);
        }
    }
    out.truncate(50);
    Ok(out)
}

/// Фото исполнителя/сообщества: по id (`123`, `-123`, `id:123`, `club123`, `vk:-123`)
/// или по короткому имени страницы. Для отображаемого имени с пробелами вернёт `None`.
/// Ошибки сети логируются и дают `None`.
pub fn artist_photo(query_or_id: &str) -> Option<String> {
    let mut raw = query_or_id.trim();
    raw = raw.strip_prefix("vk:").unwrap_or(raw).trim();
    raw = raw.trim_start_matches('@').trim_end_matches('/');
    if let Some(rest) = raw.strip_prefix("https://vk.com/").or_else(|| raw.strip_prefix("https://m.vk.com/")).or_else(|| raw.strip_prefix("vk.com/")) {
        raw = rest.trim_end_matches('/');
    }
    if raw.is_empty() {
        return None;
    }
    if let Some(n) = parse_performer_id(raw) {
        if is_artist_entity(raw) {
            // Артист-сущность ВК: фото через users.get/groups.getById не получить.
            return None;
        }
        let key = if is_group_ref(raw) { format!("-{n}") } else { n.to_string() };
        if let Some(url) = cached_cover(&key) {
            return Some(url);
        }
        fetch_covers(std::slice::from_ref(&key));
        return cached_cover(&key);
    }
    match api_call("utils.resolveScreenName", &[("screen_name", raw)]) {
        Ok(v) => {
            let r = response(&v);
            let oid = r["object_id"].as_i64().unwrap_or(0);
            let kind = r["type"].as_str().unwrap_or("");
            if oid == 0 {
                return None;
            }
            let key = match kind {
                "user" => oid.abs().to_string(),
                "group" | "page" | "community" => format!("-{}", oid.abs()),
                _ => return None,
            };
            if let Some(url) = cached_cover(&key) {
                return Some(url);
            }
            fetch_covers(std::slice::from_ref(&key));
            cached_cover(&key)
        }
        Err(e) => {
            crate::config::log(format!("ВКонтакте: страница исполнителя «{raw}» не найдена: {e}"));
            None
        }
    }
}

/// Карточка исполнителя для мобильного и десктопа: (имя, фото, треки).
/// Ключ — `{id}` или `{id}|{имя}` (имя из строки трека: для артист-сущностей ВК id `1764…`
/// `audio.get` недоступен, и треки ищутся по имени).
pub fn artist(query_or_id: &str) -> Res<(String, Option<String>, Vec<Track>)> {
    let (q, given) = match query_or_id.split_once('|') {
        Some((a, b)) => (a.trim(), b.trim()),
        None => (query_or_id.trim(), ""),
    };
    if q.is_empty() && given.is_empty() {
        return Err("ВКонтакте: не указан исполнитель".into());
    }
    let id_like = parse_performer_id(q).is_some() && !q.contains(' ');
    // Числовой id — тянем аудио страницы (если это пользователь/сообщество) и поиск по имени.
    let key_id = parse_performer_id(q).map(|n| if is_group_ref(q) { format!("-{n}") } else { n.to_string() });
    let search_name = if !given.is_empty() { given } else if !id_like { q } else { "" };
    let tracks = artist_tracks(search_name, key_id.as_deref())?;
    let name = if !given.is_empty() {
        given.to_string()
    } else if id_like {
        // Числовой id — имя берём из первого трека.
        tracks
            .first()
            .map(|t| t.artists.trim().to_string())
            .filter(|n| !n.is_empty() && n != "ВКонтакте")
            .unwrap_or_else(|| "ВКонтакте".to_string())
    } else {
        q.to_string()
    };
    Ok((name, artist_photo(q), tracks))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artist_entity_ids_match_by_digits() {
        let item = serde_json::json!({
            "id": 1, "owner_id": -5, "artist": "Серёга Пират", "title": "X",
            "main_artists": [{"id": "1764070356318018331", "name": "Серёга Пират"}]
        });
        let t = track_from_audio(&item).unwrap();
        assert!(artist_id_matches(&t, Some("-1764070356318018331")));
        assert!(artist_id_matches(&t, Some("1764070356318018331")));
        assert!(artist_id_matches(&t, Some("vk:1764070356318018331")));
        assert!(!artist_id_matches(&t, Some("42")));
        assert!(is_artist_entity("1764070356318018331"));
        assert!(is_artist_entity("-1764070356318018331"));
        assert!(!is_artist_entity("-2000131885"));
    }

    #[test]
    fn artist_filter_matches_names_and_owner() {
        let item = serde_json::json!({
            "id": 456, "owner_id": 123, "artist": "Кино", "title": "Звезда",
            "main_artists": [{"id": "-42", "name": "Кино"}]
        });
        let t = track_from_audio(&item).unwrap();
        assert!(artist_matches(&t, "кино"));
        assert!(artist_matches(&t, "КИ"));
        assert!(!artist_matches(&t, "Машина"));
        assert!(artist_matches(&t, "  "));
        // Владелец трека (123) не совпадает с id исполнителя (42).
        assert!(!owner_matches(&t, Some("42")));
        assert!(owner_matches(&t, Some("123")));
        assert!(owner_matches(&t, Some(" id:123 ")));
        assert!(!owner_matches(&t, None));
        assert_eq!(parse_performer_id("id:123"), Some(123));
        assert_eq!(parse_performer_id("-456"), Some(456));
        assert_eq!(parse_performer_id("club789"), Some(789));
        assert_eq!(parse_performer_id("public12"), Some(12));
        assert_eq!(parse_performer_id("abc"), None);
        assert_eq!(parse_performer_id("0"), None);
    }

    #[test]
    fn missing_album_thumb_falls_back_to_cached_performer_photo() {
        cover_cache().lock().unwrap().insert("-9001".into(), "https://img/artist.jpg".into());
        cover_cache().lock().unwrap().insert("9002".into(), "".into());
        let no_thumb = serde_json::json!({
            "id": 1, "owner_id": -9001, "artist": "Группа", "title": "Песня",
            "main_artists": [{"id": "-9001", "name": "Группа"}], "album": {"id": 1, "title": "A", "thumb": {}}
        });
        let t = track_from_audio(&no_thumb).unwrap();
        assert_eq!(t.cover.as_deref(), Some("https://img/artist.jpg"));
        // Запомнили, что фото нет — обложка остаётся пустой.
        let none_photo = serde_json::json!({
            "id": 2, "owner_id": 9002, "artist": "Певец", "title": "Песня",
            "performer_id": 9002
        });
        assert_eq!(track_from_audio(&none_photo).unwrap().cover, None);
        // Альбомная обложка важнее фото исполнителя.
        cover_cache().lock().unwrap().insert("9003".into(), "https://img/artist.jpg".into());
        let with_thumb = serde_json::json!({
            "id": 3, "owner_id": 9003, "artist": "Певец", "title": "Песня",
            "main_artists": [{"id": 9003, "name": "Певец"}],
            "album": {"id": 2, "title": "B", "thumb": {"photo_300": "https://img/album.jpg"}}
        });
        assert_eq!(track_from_audio(&with_thumb).unwrap().cover.as_deref(), Some("https://img/album.jpg"));
        assert_eq!(performer_key(&no_thumb).as_deref(), Some("-9001"));
        assert_eq!(performer_key(&none_photo).as_deref(), Some("9002"));
    }

    #[test]
    fn groups_items_handles_response_shapes() {
        assert_eq!(groups_items(&serde_json::json!({"response": [{"id": 1}]})).len(), 1);
        assert_eq!(groups_items(&serde_json::json!({"response": {"groups": [{"id": 1}, {"id": 2}]}})).len(), 2);
        assert_eq!(groups_items(&serde_json::json!({"response": {"items": [{"id": 3}]}})).len(), 1);
        assert!(groups_items(&serde_json::json!({"response": {}})).is_empty());
    }

    #[test]
    fn cookie_jar_merges_updates_and_deletes() {
        let mut jar = String::new();
        set_cookie(&mut jar, "remixstid=abc123; Path=/; Domain=vk.ru; Expires=Mon, 20 Dec 2027 01:29:38 GMT; Secure; SameSite=None");
        set_cookie(&mut jar, "remixlang=0; Path=/; Domain=.vk.ru");
        assert_eq!(jar, "remixstid=abc123; remixlang=0");
        // Повторная установка обновляет значение, а не дублирует имя.
        set_cookie(&mut jar, "remixstid=xyz789; Path=/");
        assert_eq!(jar, "remixstid=xyz789; remixlang=0");
        // Удалённая cookie (DELETED / истёкшая) убирается.
        set_cookie(&mut jar, "remixlang=1");
        set_cookie(&mut jar, "remixlang=DELETED; expires=Thu, 01 Jan 1970 00:00:01 GMT; path=/");
        assert_eq!(jar, "remixstid=xyz789");
        set_cookie(&mut jar, "remixstid=; max-age=0");
        assert_eq!(jar, "");
        set_cookie(&mut jar, "remixir=DELETED; expires=Thu, 01 Jan 1970 00:00:01 GMT; path=/; domain=.vk.ru");
        assert_eq!(jar, "");
    }

    #[test]
    fn window_init_and_vk_id_errors() {
        let html = r#"<script>window.init = {"auth":{"host_app_id":"7913379","anonymous_token":"anonym.abc"}};
      window.other = 1;</script>"#;
        let init = parse_window_init(html).unwrap();
        assert_eq!(json_id(&init["auth"]["host_app_id"]).as_deref(), Some("7913379"));
        assert_eq!(init["auth"]["anonymous_token"].as_str(), Some("anonym.abc"));
        assert!(parse_window_init("<html></html>").is_err());
        // Статус 2 ожидает ошибку в error_msg, статус 5 — код подтверждения.
        assert!(vk_error(&serde_json::json!({"error":{"error_code":5,"error_msg":"User authorization failed"}}))
            .unwrap()
            .contains("User authorization failed"));
        assert!(vk_error(&serde_json::json!({"error":{"error_code":100,"error_msg":"qr_expired"}})).unwrap().contains("устарел"));
        assert!(vk_error(&serde_json::json!({"type":"error","error_info":"invalid code"})).unwrap().contains("invalid code"));
        assert!(vk_error(&serde_json::json!({"response":{"status":0}})).is_none());
        assert!(vk_error(&serde_json::json!({"data":{"access_token":"x"}})).is_none());
        // Параметры QR-страницы и redirect_uri кодируются как URLSearchParams.
        assert_eq!(percent_encode("https://vk.ru/"), "https%3A%2F%2Fvk.ru%2F");
        assert_eq!(percent_encode(QR_ACTION_B64), QR_ACTION_B64);
        assert_eq!(random_letters(6).len(), 6);
        assert!(random_letters(6).bytes().all(|b| b.is_ascii_lowercase()));
    }

    #[test]
    fn api_error_codes_are_described() {
        assert_eq!(parse_response(r#"{"error":{"error_code":5,"error_msg":"User authorization failed"}}"#).unwrap_err(), "ВКонтакте: сессия истекла — войдите заново");
        assert!(parse_response(r#"{"error":{"error_code":6,"error_msg":"Too many requests"}}"#).unwrap_err().contains("слишком много запросов"));
        let ban = parse_response(r#"{"error":{"error_code":5,"error_msg":"User authorization failed: user is blocked.","ban_info":{"member_name":"Денис","message":"Ваша страница заблокирована","restore_url":"https://m.vk.com/login?act=blocked"}}}"#).unwrap_err();
        assert!(ban.contains("Ваша страница заблокирована") && ban.contains("Денис") && !ban.contains("сессия истекла"), "{ban}");
        assert!(parse_response(r#"{"execute_errors":[{"method":"audio.getPlaylist","error_code":3,"error_msg":"Unknown method passed"}]}"#).unwrap_err().contains("метод недоступен"));
        assert_eq!(parse_response(r#"{"response":{"count":1,"items":[]}}"#).unwrap()["response"]["count"], 1);
    }

    #[test]
    fn audio_item_becomes_vk_track() {
        let item = serde_json::json!({
            "id": 456, "owner_id": 123, "artist": "Исполнитель", "title": "Песня", "duration": 200,
            "url": "https://example.invalid/a.mp3", "access_key": "abc123",
            "album": {"id": 7, "owner_id": 123, "title": "Альбом", "thumb": {"photo_600": "https://img/600.jpg"}},
            "main_artists": [{"id": "42", "name": "Исполнитель"}],
            "is_explicit": false, "has_lyrics": true
        });
        let t = track_from_audio(&item).unwrap();
        assert_eq!(t.id, "vk:123_456_abc123");
        assert_eq!(t.title, "Песня");
        assert_eq!(t.artists, "Исполнитель");
        assert_eq!(t.duration_ms, 200_000);
        assert_eq!(t.cover.as_deref(), Some("https://img/600.jpg"));
        assert_eq!(t.album_title, "Альбом");
        assert!(t.lyrics);
        assert_eq!(track_from_audio(&serde_json::json!({"id": 1, "owner_id": -5, "title": "X"})).unwrap().id, "vk:-5_1");
        assert_eq!(bare_parts("vk:123_456_abc").unwrap(), ("123".into(), "456".into()));
        assert_eq!(bare_parts("vk:-5_1").unwrap(), ("-5".into(), "1".into()));
        assert!(bare_parts("vk:bad").is_err());
    }
}
