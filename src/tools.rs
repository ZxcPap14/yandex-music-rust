//! Встроенные внешние утилиты: yt-dlp и ffmpeg лежат сжатыми внутри exe
//! и один раз распаковываются в кэш (`%LOCALAPPDATA%\music-rust\tools`).

use std::path::PathBuf;
use std::sync::OnceLock;

const YTDLP_REV: &str = "yt-dlp-2026.12.12";
const FFMPEG_REV: &str = "ffmpeg-6.1.1-essentials";
const YTDLP_ZLIB: &[u8] = include_bytes!("../assets/tools/yt-dlp.exe.zlib");
const FFMPEG_ZLIB: &[u8] = include_bytes!("../assets/tools/ffmpeg.exe.zlib");

fn dir() -> PathBuf {
    crate::config::cache_dir().join("tools")
}

fn unpack(name: &str, rev: &str, data: &[u8]) -> PathBuf {
    let path = dir().join(name);
    let marker = dir().join(format!("{name}.ver"));
    let check = |want: &str| {
        std::fs::read_to_string(&marker).ok().as_deref() == Some(want)
            && std::fs::metadata(&path).map(|m| m.is_file() && m.len() > 0).unwrap_or(false)
    };
    if check(rev) {
        return path;
    }
    let started = std::time::Instant::now();
    match miniz_oxide::inflate::decompress_to_vec_zlib(data) {
        Ok(bytes) => {
            let tag = format!("{rev}:{}", bytes.len());
            let _ = std::fs::create_dir_all(dir());
            let tmp = dir().join(format!("{name}.{}.part", std::process::id()));
            let ok = std::fs::write(&tmp, &bytes).is_ok()
                && (std::fs::remove_file(&path).is_ok() || !path.exists())
                && std::fs::rename(&tmp, &path).is_ok();
            if ok {
                let _ = std::fs::write(&marker, tag);
                let _ = crate::config::log(format!(
                    "Инструменты: распакован {name} ({} МБ) в {} за {} мс",
                    bytes.len() / (1024 * 1024),
                    path.display(),
                    started.elapsed().as_millis()
                ));
                return path;
            }
            let _ = std::fs::remove_file(&tmp);
            let _ = crate::config::log(format!("Инструменты: не удалось записать {}", path.display()));
        }
        Err(e) => {
            let _ = crate::config::log(format!("Инструменты: не удалось распаковать {name}: {e}"));
        }
    }
    // Совсем не вышло — вдруг утилита есть в PATH.
    PathBuf::from(name)
}

pub fn ytdlp() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| match std::env::var_os("MUSIC_RUST_YTDLP") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => unpack("yt-dlp.exe", YTDLP_REV, YTDLP_ZLIB),
    })
    .clone()
}

pub fn ffmpeg() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| match std::env::var_os("MUSIC_RUST_FFMPEG") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => unpack("ffmpeg.exe", FFMPEG_REV, FFMPEG_ZLIB),
    })
    .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_tools_are_valid_pe_files() {
        for (name, data) in [("ffmpeg", FFMPEG_ZLIB), ("yt-dlp", YTDLP_ZLIB)] {
            let full = miniz_oxide::inflate::decompress_to_vec_zlib(data).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(full.starts_with(b"MZ"), "{name}: не PE-файл");
            assert!(full.len() > 1024 * 1024, "{name}: подозрительно маленький");
        }
    }
}
