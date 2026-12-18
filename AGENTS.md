# AGENTS.md — yandex-music-rust (ветка `sc`)

Личный Windows-форк Яндекс Музыки Rust (Яндекс Музыка + SoundCloud + YouTube Music).
Проект живёт в `D:\ai test\yandex-music-rust`; инструменты Rust — в `D:\ai test\rustup` и `D:\ai test\cargo`.

## Сборка и тесты

```powershell
$env:RUSTUP_HOME='D:\ai test\rustup'; $env:CARGO_HOME='D:\ai test\cargo'
& 'D:\ai test\cargo\bin\cargo.exe' build --release --bin music-rust    # ~5 мин, exe ~62 МБ
& 'D:\ai test\cargo\bin\cargo.exe' test --release --bin music-rust     # ~5 мин, 140+ тестов
# живая проверка апдейтера (нужен релиз новее текущей версии на GitHub):
& 'D:\ai test\cargo\bin\cargo.exe' test --release --bin music-rust live_release_check_works -- --ignored --nocapture
```

Перед сборкой закрыть запущенный `music-rust.exe` (иначе линковка упадёт на занятом файле).
9 предупреждений `dead_code` — известные, не трогать.

## Установщик

```powershell
powershell -ExecutionPolicy Bypass -File packaging\windows\build-installer.ps1
```

- Нужен Inno Setup 6.3+ / 7 (`ISCC.exe`, ищется в `%TEMP%\opencode\inno-setup\tool\ISCC.exe` и Program Files).
- Скрипт распаковывает `assets\tools\*.zlib` в `target\installer\stage\tools\{yt-dlp,ffmpeg}.exe`.
- Установщик: `target\installer\music-rust-windows-x64-setup.exe`.
- Компоненты `service_yandex` / `service_soundcloud` / `service_youtube` пишут `services.txt` рядом с exe;
  при первом запуске приложение применяет его (если `services_initialized == false`).
- `tools\yt-dlp.exe` и `tools\ffmpeg.exe` ставятся только с компонентом `service_youtube`.
  `[InstallDelete]` удаляет `{app}\tools` перед установкой, чтобы обновление без YouTube не оставляло старые утилиты.

## Как устроены утилиты YouTube Music

- В exe не вшиты (`src/tools.rs`). Поиск: env `MUSIC_RUST_YTDLP`/`MUSIC_RUST_FFMPEG` → `{папка exe}\tools` →
  `%LOCALAPPDATA%\music-rust\tools` → `PATH`.
- Доустановка: `tools::install_from_github()` качает `yt-dlp.exe.zlib` и `ffmpeg.exe.zlib` из
  `releases/latest` репозитория `ZxcPap14/yandex-music-rust`, сверяет `digest` (sha256), распаковывает в кэш.
  Кнопка — «Настройки YouTube Music» → «Утилиты YouTube Music».

## Обновления в приложении

- `src/update.rs`: `releases/latest` → ассет `music-rust.exe` (+ `digest` sha256) → скачивание → замена exe →
  перезапуск с `--after-update`. `REPOSITORY` берётся из `Cargo.toml` (`repository`), обновления включены всегда.
- Версия форка: `Cargo.toml` `version = "X.Y.Z-sc"`, тег релиза `vX.Y.Z-sc`. Для апдейтера новая версия должна
  быть строго больше текущей по первым трём числам.
- В релизе обязательны ассеты: `music-rust.exe`, `music-rust-windows-x64-setup.exe`,
  `music-rust-windows-x64-portable.zip`, `yt-dlp.exe.zlib`, `ffmpeg.exe.zlib`, `SHA256SUMS.txt`.

## Чего не трогать

- Обход DataDome/captcha SoundCloud — не нужен (лайки SoundCloud через API блокируются 403, это известно).
- Прокси YouTube Music — HTTP/HTTPS; `socks://` не поддерживается (в reqwest нет фичи `socks`), в UI так и написано.
- Не пушить и не публиковать релизы без запроса пользователя (кроме явной просьбы обновить GitHub-страницу/релиз).

## Проверка

- Всё видимое глазами (UI, установщик) проверять скриншотами: `cd C:\Users\zxcPap14\opencode-shots; node shot.js snapwin --title "Яндекс Музыка Rust"`; окна Inno Setup — через `PrintWindow` по `MainWindowHandle`.
- Лог приложения: `%APPDATA%\music-rust\log.txt`; конфиг: `%APPDATA%\music-rust\config.json`.
- Документация: `README.md` (страница GitHub), `packaging/windows/README.md`, `assets/tools/README.md` (→ `TOOLS.txt`), `SOUNDCLOUD.md`.
