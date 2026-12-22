//! Обновления через релизы GitHub, как у оригинала: проверка раз в полчаса, тост
//! «Доступна версия …» с кнопкой «Обновить». Приложение — один exe, поэтому кнопка
//! скачивает `music-rust.exe` нового релиза, сверяет SHA-256 с тем, что показывает GitHub,
//! и подменяет собой запущенный файл: Windows не даёт перезаписать работающий exe, но даёт
//! его переименовать. Старый файл (`*.old.exe`) удаляется при следующем запуске.
//! Если папка недоступна для записи, кнопка открывает страницу релиза. На Linux — всегда её.
//! На Android вместо exe — APK под архитектуру (`download_apk`), его ставит системный
//! установщик через `ApkProvider` (см. `android/java/.../Updater.java`).

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Как часто спрашивать GitHub. У оригинала UPDATE_POLL_INTERVAL_MS — те же 30 минут.
pub const POLL: Duration = Duration::from_secs(30 * 60);

/// Имя exe в релизе.
#[cfg_attr(not(windows), allow(dead_code))] // на Linux/macOS exe не скачивается, константа нужна тестам
const ASSET: &str = concat!(env!("CARGO_PKG_NAME"), ".exe");

/// Проверка включена в настройках («Проверять обновления»).
pub static ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
/// В форке обновления включены всегда: репозиторий в Cargo.toml указывает на форк.
pub const AVAILABLE: bool = !REPOSITORY.is_empty();

pub fn releases_url() -> String {
    format!("{REPOSITORY}/releases")
}

/// Аргумент, с которым обновлённый exe ждёт, пока закроется старый.
pub const AFTER_UPDATE: &str = "--after-update";

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    /// Страница релиза на GitHub.
    pub page: String,
    /// Exe: адрес, размер и SHA-256. Нет — обновить можно только руками.
    pub exe: Option<(String, u64, String)>,
    /// APK (Android, а также в релизе для десктопа): адрес, размер и SHA-256.
    pub apk: Option<(String, u64, String)>,
    /// Описание релиза с GitHub (обрезано до 4000 символов).
    pub notes: String,
}

/// Имя APK-ассета релиза для архитектуры (`std::env::consts::ARCH`).
fn asset_name(arch: &str) -> &'static str {
    if arch == "aarch64" {
        "music-rust-android-arm64-v8a.apk"
    } else {
        "music-rust-android-x86_64.apk"
    }
}

fn client() -> Result<reqwest::blocking::Client, String> {
    crate::http_tls::builder()
        // GitHub API без User-Agent отвечает 403.
        .user_agent(concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())
}

/// «v1.2.3» / «1.2.3» → (1, 2, 3). Пре-релизы (`/releases/latest` их и так не отдаёт) не нужны.
fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let mut it = s.trim().trim_start_matches('v').split(['.', '-']).map(|p| p.parse::<u32>());
    Some((it.next()?.ok()?, it.next()?.ok()?, it.next().unwrap_or(Ok(0)).ok()?))
}

/// Последний релиз, если он новее запущенной версии.
pub fn check() -> Result<Option<Release>, String> {
    check_against(env!("CARGO_PKG_VERSION"))
}

fn check_against(version: &str) -> Result<Option<Release>, String> {
    if !AVAILABLE {
        return Ok(None);
    }
    let api = REPOSITORY.replace("https://github.com/", "https://api.github.com/repos/");
    let resp = client()?.get(format!("{api}/releases/latest")).send().map_err(|e| crate::config::chain(&e))?;
    // 404 — релизов ещё нет.
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !resp.status().is_success() {
        return Err(format!("GitHub: HTTP {}", resp.status()));
    }
    let v: serde_json::Value = resp.json().map_err(|e| e.to_string())?;
    let tag = v.get("tag_name").and_then(|t| t.as_str()).ok_or("в релизе нет версии")?;
    let (Some(latest), Some(cur)) = (parse_version(tag), parse_version(version)) else {
        return Err(format!("непонятная версия {tag}"));
    };
    if latest <= cur {
        return Ok(None);
    }
    #[cfg(target_os = "macos")]
    if !v.get("assets").and_then(|assets| assets.as_array()).is_some_and(|assets| {
        assets.iter().any(|asset| asset.get("name").and_then(|name| name.as_str()) == Some(concat!(env!("CARGO_PKG_NAME"), "-macos-arm64.dmg")))
    }) {
        return Ok(None);
    }
    let assets = v.get("assets").and_then(|a| a.as_array());
    let pick = |name: &str| -> Option<(String, u64, String)> {
        let a = assets?.iter().find(|a| a.get("name").and_then(|n| n.as_str()) == Some(name))?;
        let url = a.get("browser_download_url")?.as_str()?.to_string();
        let size = a.get("size")?.as_u64()?;
        let sha = a.get("digest")?.as_str()?.strip_prefix("sha256:")?.to_ascii_lowercase();
        Some((url, size, sha))
    };
    // На Linux exe не нужен: новый пакет ставится со страницы релиза.
    #[cfg(windows)]
    let exe = pick(ASSET);
    #[cfg(not(windows))]
    let exe = None;
    // APK есть в релизе всегда; на Android без него обновиться нельзя, на десктопе просто лежит рядом.
    let apk = pick(asset_name(std::env::consts::ARCH));
    Ok(Some(Release {
        version: tag.trim_start_matches('v').to_string(),
        // Страницу откроет браузер системы: адрес из ответа берём, только если это https.
        page: v
            .get("html_url")
            .and_then(|u| u.as_str())
            .and_then(crate::client::browser_url)
            .unwrap_or_else(|| env!("CARGO_PKG_REPOSITORY").to_string()),
        exe,
        apk,
        notes: v.get("body").and_then(|b| b.as_str()).unwrap_or("").chars().take(4000).collect(),
    }))
}

/// Скачивает файл релиза и сверяет размер и SHA-256.
fn fetch(url: &str, size: u64, sha: &str) -> Result<Vec<u8>, String> {
    let bytes = client()?
        .get(url)
        .timeout(Duration::from_secs(600))
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.bytes())
        .map_err(|e| format!("загрузка: {}", crate::config::chain(&e)))?;
    if bytes.len() as u64 != size {
        return Err("файл скачался не целиком".into());
    }
    let got: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if got != sha {
        return Err("контрольная сумма не совпала".into());
    }
    Ok(bytes.to_vec())
}

fn old_path(exe: &Path) -> PathBuf {
    exe.with_extension("old.exe")
}

/// Скачать новый exe, проверить и поставить на место запущенного. Долго: звать из фонового
/// потока. После успеха нужно запустить [`relaunch`] и закрыться.
pub fn install(r: &Release) -> Result<PathBuf, String> {
    let (url, size, sha) = r.exe.as_ref().ok_or("у релиза нет exe")?;
    let bytes = fetch(url, *size, sha)?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let new = exe.with_extension("new.exe");
    std::fs::write(&new, &bytes).map_err(|e| format!("нет доступа к папке {}: {e}", exe.parent().unwrap_or(&exe).display()))?;
    let old = old_path(&exe);
    let _ = std::fs::remove_file(&old);
    if let Err(e) = std::fs::rename(&exe, &old) {
        let _ = std::fs::remove_file(&new);
        return Err(format!("не удалось заменить exe: {e}"));
    }
    if let Err(e) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(format!("не удалось заменить exe: {e}"));
    }
    Ok(exe)
}

/// Скачать APK релиза в `dest` (папка создаётся), сверить размер и SHA-256, вернуть путь.
/// Долго: звать из фонового потока. На Android `dest` должен лежать в `cache/updates/` —
/// только оттуда файл отдаёт `ApkProvider` для установщика.
pub fn download_apk(r: &Release, dest: &Path) -> Result<PathBuf, String> {
    download_apk_with_progress(r, dest, |_, _| {})
}

/// То же, что [`download_apk`], но с отчётом о прогрессе: `progress(скачано_байт, всего_байт)`.
/// Потоковое чтение ответа (не держит весь APK в памяти), запись во временный файл рядом
/// с `dest`; при ошибке проверки файл удаляется.
pub fn download_apk_with_progress(r: &Release, dest: &Path, mut progress: impl FnMut(u64, u64)) -> Result<PathBuf, String> {
    let (url, size, sha) = r.apk.as_ref().ok_or("у релиза нет apk для Android")?;
    let mut resp = client()?
        .get(url)
        .timeout(Duration::from_secs(600))
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("загрузка: {}", crate::config::chain(&e)))?;
    let total = resp.content_length().filter(|&n| n > 0).unwrap_or(*size);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("нет доступа к папке {}: {e}", parent.display()))?;
    }
    let tmp = dest.with_extension("apk.part");
    let mut file = std::fs::File::create(&tmp).map_err(|e| format!("не удалось записать {}: {e}", tmp.display()))?;
    progress(0, total);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut done: u64 = 0;
    loop {
        let n = std::io::Read::read(&mut resp, &mut buf).map_err(|e| format!("загрузка: {}", crate::config::chain(&e)))?;
        if n == 0 {
            break;
        }
        std::io::Write::write_all(&mut file, &buf[..n]).map_err(|e| format!("не удалось записать {}: {e}", tmp.display()))?;
        hasher.update(&buf[..n]);
        done += n as u64;
        progress(done.min(total), total);
    }
    drop(file);
    let fail = |msg: String| -> Result<PathBuf, String> {
        let _ = std::fs::remove_file(&tmp);
        Err(msg)
    };
    if done != *size {
        return fail("файл скачался не целиком".into());
    }
    let got: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if got != *sha {
        return fail("контрольная сумма не совпала".into());
    }
    std::fs::rename(&tmp, dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("не удалось записать {}: {e}", dest.display())
    })?;
    Ok(dest.to_path_buf())
}

#[cfg(target_os = "android")]
const WHATS_NEW_FILE: &str = "whats-new.txt";
#[cfg(target_os = "android")]
const WHATS_NEW_VERSION_FILE: &str = "whats-new-version.txt";

/// Сохранить «Что нового» (notes релиза и его версию) перед установкой APK из приложения.
/// Покажется при следующем запуске, когда `CARGO_PKG_VERSION` совпадёт с версией релиза.
#[cfg(target_os = "android")]
pub fn save_whats_new(version: &str, notes: &str) {
    let dir = crate::config::dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join(WHATS_NEW_FILE), notes);
    let _ = std::fs::write(dir.join(WHATS_NEW_VERSION_FILE), version);
}

/// «Что нового» для текущей запущенной версии, если оно сохранено (файлы не трогает).
/// Если версия не совпала, устаревшие файлы сразу удаляются.
#[cfg(target_os = "android")]
pub fn read_whats_new() -> Option<String> {
    let dir = crate::config::dir();
    let version = std::fs::read_to_string(dir.join(WHATS_NEW_VERSION_FILE)).ok()?;
    if version.trim() != env!("CARGO_PKG_VERSION") {
        clear_whats_new();
        return None;
    }
    let notes = std::fs::read_to_string(dir.join(WHATS_NEW_FILE)).unwrap_or_default();
    let text = notes.trim().to_string();
    if text.is_empty() {
        return None;
    }
    Some(text)
}

/// Пользователь закрыл «Что нового» — файлы больше не нужны.
#[cfg(target_os = "android")]
pub fn clear_whats_new() {
    let dir = crate::config::dir();
    let _ = std::fs::remove_file(dir.join(WHATS_NEW_FILE));
    let _ = std::fs::remove_file(dir.join(WHATS_NEW_VERSION_FILE));
}

/// Запустить обновлённый exe. Он дождётся, пока этот процесс закроется.
pub fn relaunch(exe: &Path) -> Result<(), String> {
    std::process::Command::new(exe)
        .arg(AFTER_UPDATE)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("новая версия не запустилась: {e}"))
}

/// Убрать exe прошлой версии, оставшийся после обновления. Старый процесс может ещё
/// завершаться и держать файл, поэтому пробуем несколько раз в фоне.
pub fn cleanup() {
    let Ok(exe) = std::env::current_exe() else { return };
    let old = old_path(&exe);
    if !old.exists() {
        return;
    }
    std::thread::spawn(move || {
        for _ in 0..10 {
            if std::fs::remove_file(&old).is_ok() || !old.exists() {
                return;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("v0.2.0"), Some((0, 2, 0)));
        assert_eq!(parse_version("1.10"), Some((1, 10, 0)));
        assert!(parse_version("v0.10.0") > parse_version("0.9.9"));
        assert_eq!(parse_version("v1.3.7-sc"), Some((1, 3, 7)));
        assert_eq!(parse_version("1.3.7-sc"), Some((1, 3, 7)));
        assert_eq!(parse_version("latest"), None);
    }

    #[test]
    fn paths() {
        assert_eq!(old_path(Path::new(r"C:\a\music-rust.exe")), Path::new(r"C:\a\music-rust.old.exe"));
        assert_eq!(ASSET, "music-rust.exe");
    }

    #[test]
    fn apk_asset_names() {
        assert_eq!(asset_name("aarch64"), "music-rust-android-arm64-v8a.apk");
        assert_eq!(asset_name("x86_64"), "music-rust-android-x86_64.apk");
    }

    #[test]
    #[ignore = "network: GitHub releases"]
    fn live_release_check_works() {
        let older = check_against("1.3.6").expect("check").expect("release newer than 1.3.6");
        assert!(older.exe.is_some(), "у релиза нет music-rust.exe с digest");
        assert!(older.version.starts_with("1.3."), "неожиданная версия релиза: {}", older.version);
        assert!(check().expect("check").is_none());
    }
}
