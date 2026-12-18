# Утилиты YouTube Music (Windows x64)

`yt-dlp` и `ffmpeg` нужны только режиму YouTube Music. В exe они не вшиты:

- установщик кладёт их в `tools\` рядом с `music-rust.exe`, если выбран компонент «YouTube Music»;
- если компонент не выбирали, приложение доустанавливает их с GitHub в `%LOCALAPPDATA%\music-rust\tools`
  (Настройки YouTube Music → «Установить с GitHub»).

В репозитории они лежат сжатыми (zlib), чтобы не раздувать git. Из этих же файлов собирается
установщик, и эти же файлы приложение скачивает с последнего релиза GitHub.

- `yt-dlp.exe.zlib` — [yt-dlp 2026.12.12](https://github.com/yt-dlp/yt-dlp/releases/tag/2026.12.12), `yt-dlp.exe` (23 676 803 Б).
- `ffmpeg.exe.zlib` — [ffmpeg 6.1.1 essentials](https://github.com/eugeneware/ffmpeg-static/releases/tag/b6.1.1), `ffmpeg-win32-x64` (82 797 568 Б, GPLv3, gyan.dev essentials build).

Переменные окружения `MUSIC_RUST_YTDLP` и `MUSIC_RUST_FFMPEG` позволяют подменить путь
для отладки. Имена файлов в релизе — `yt-dlp.exe.zlib` и `ffmpeg.exe.zlib` (константы
`YTDLP_ASSET` / `FFMPEG_ASSET` в `src/tools.rs`). SHA-256 берётся из `digest` ассета GitHub.
