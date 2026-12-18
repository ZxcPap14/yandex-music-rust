//! Внешние утилиты YouTube Music: yt-dlp и ffmpeg.
//!
//! В exe не вшиты. Установщик кладёт их в `{app}\tools` при выбранном компоненте
//! YouTube Music; если компонент не ставили, приложение доустанавливает утилиты
//! с GitHub в кэш (`%LOCALAPPDATA%\music-rust\tools`).

use std::path::PathBuf;
use std::time::Duration;

const YTDLP: &str = "yt-dlp.exe";
const FFMPEG: &str = "ffmpeg.exe";
const YTDLP_ASSET: &str = "yt-dlp.exe.zlib";
const FFMPEG_ASSET: &str = "ffmpeg.exe.zlib";

fn dir() -> PathBuf {
    crate::config::cache_dir().join("tools")
}

fn find(name: &str, env: &str) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(env).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    if let Some(exe) = std::env::current_exe().ok() {
        if let Some(p) = exe.parent().map(|d| d.join("tools").join(name)).filter(|p| p.is_file()) {
            return Some(p);
        }
    }
    let cached = dir().join(name);
    if cached.is_file() {
        return Some(cached);
    }
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths).map(|d| d.join(name)).find(|p| p.is_file())
}

pub fn ytdlp() -> PathBuf {
    find(YTDLP, "MUSIC_RUST_YTDLP").unwrap_or_else(|| PathBuf::from(YTDLP))
}

pub fn ffmpeg() -> PathBuf {
    find(FFMPEG, "MUSIC_RUST_FFMPEG").unwrap_or_else(|| PathBuf::from(FFMPEG))
}

/// Обе утилиты доступны: рядом с exe, в кэше, в PATH или через переменные окружения.
pub fn installed() -> bool {
    find(YTDLP, "MUSIC_RUST_YTDLP").is_some() && find(FFMPEG, "MUSIC_RUST_FFMPEG").is_some()
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

struct Asset {
    url: String,
    size: u64,
    sha: String,
}

/// Доустановить yt-dlp и ffmpeg с последнего релиза GitHub в кэш. Долго (около 53 МБ):
/// звать из фонового потока.
pub fn install_from_github() -> Result<(), String> {
    let client = crate::http_tls::builder()
        .user_agent(concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(600))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let api = crate::update::REPOSITORY.replace("https://github.com/", "https://api.github.com/repos/");
    let release: serde_json::Value = client
        .get(format!("{api}/releases/latest"))
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.json())
        .map_err(|e| format!("GitHub: {}", crate::config::chain(&e)))?;

    let pick = |name: &str| -> Result<Asset, String> {
        let a = release
            .get("assets")
            .and_then(|v| v.as_array())
            .and_then(|assets| assets.iter().find(|a| a.get("name").and_then(|n| n.as_str()) == Some(name)))
            .ok_or_else(|| format!("в последнем релизе нет {name}"))?;
        let url = a.get("browser_download_url").and_then(|u| u.as_str()).ok_or("у файла нет ссылки")?.to_string();
        let size = a.get("size").and_then(|s| s.as_u64()).ok_or("у файла нет размера")?;
        let sha = a
            .get("digest")
            .and_then(|d| d.as_str())
            .and_then(|d| d.strip_prefix("sha256:"))
            .ok_or("у файла нет SHA-256")?
            .to_ascii_lowercase();
        Ok(Asset { url, size, sha })
    };
    let jobs = [(pick(YTDLP_ASSET)?, YTDLP), (pick(FFMPEG_ASSET)?, FFMPEG)];

    std::fs::create_dir_all(dir()).map_err(|e| format!("не удалось создать {}: {e}", dir().display()))?;
    for (asset, name) in jobs {
        let started = std::time::Instant::now();
        let zipped = client
            .get(&asset.url)
            .send()
            .and_then(|r| r.error_for_status())
            .and_then(|r| r.bytes())
            .map_err(|e| format!("загрузка {name}: {}", crate::config::chain(&e)))?;
        if zipped.len() as u64 != asset.size {
            return Err(format!("{name}: скачался не целиком"));
        }
        if sha256_hex(&zipped) != asset.sha {
            return Err(format!("{name}: контрольная сумма не совпала"));
        }
        let bytes = miniz_oxide::inflate::decompress_to_vec_zlib(&zipped)
            .map_err(|e| format!("{name}: не распаковался: {e}"))?;
        if !bytes.starts_with(b"MZ") || bytes.len() < 1024 * 1024 {
            return Err(format!("{name}: файл повреждён"));
        }
        let path = dir().join(name);
        let tmp = dir().join(format!("{name}.{}.part", std::process::id()));
        let _ = std::fs::remove_file(&path);
        if std::fs::write(&tmp, &bytes).is_err() || std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("не удалось записать {}", path.display()));
        }
        let _ = crate::config::log(format!(
            "Инструменты: установлен {name} ({} МБ) в {} за {} мс",
            bytes.len() / (1024 * 1024),
            path.display(),
            started.elapsed().as_millis()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zlib_assets_are_valid_pe_files() {
        for (name, data) in [
            ("ffmpeg", include_bytes!("../assets/tools/ffmpeg.exe.zlib") as &[u8]),
            ("yt-dlp", include_bytes!("../assets/tools/yt-dlp.exe.zlib") as &[u8]),
        ] {
            let full = miniz_oxide::inflate::decompress_to_vec_zlib(data).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(full.starts_with(b"MZ"), "{name}: не PE-файл");
            assert!(full.len() > 1024 * 1024, "{name}: подозрительно маленький");
        }
        assert_eq!(YTDLP_ASSET, "yt-dlp.exe.zlib");
        assert_eq!(FFMPEG_ASSET, "ffmpeg.exe.zlib");
    }
}
