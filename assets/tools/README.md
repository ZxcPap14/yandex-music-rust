# Встроенные утилиты (Windows x64)

`src/tools.rs` кладёт эти файлы в exe через `include_bytes!` и при первом использовании
распаковывает zlib-поток в `%LOCALAPPDATA%\music-rust\tools`.

- `yt-dlp.exe.zlib` — [yt-dlp 2026.12.12](https://github.com/yt-dlp/yt-dlp/releases/tag/2026.12.12), `yt-dlp.exe` (23 676 803 Б).
- `ffmpeg.exe.zlib` — [ffmpeg 6.1.1 essentials](https://github.com/eugeneware/ffmpeg-static/releases/tag/b6.1.1), `ffmpeg-win32-x64` (82 797 568 Б, GPLv3, gyan.dev essentials build).

Переменные окружения `MUSIC_RUST_YTDLP` и `MUSIC_RUST_FFMPEG` позволяют подменить путь
для отладки. SHA-256 сжатых файлов — в `artifacts` релиза/коммите; при обновлении версии
меняйте константы `YTDLP_REV` / `FFMPEG_REV` в `src/tools.rs`.
