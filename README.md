<div align="center">

# Яндекс Музыка Rust — Windows-форк с SoundCloud, YouTube Music и ВКонтакте

Личный форк [rnqg/yandex-music-rust](https://github.com/rnqg/yandex-music-rust) (база 1.3.6) —
**Яндекс Музыка, SoundCloud, YouTube Music и ВКонтакте** в одном плеере. Ветка `sc`, репозиторий
[ZxcPap14/yandex-music-rust](https://github.com/ZxcPap14/yandex-music-rust).

**[Скачать установщик Windows x64](https://github.com/ZxcPap14/yandex-music-rust/releases/latest/download/music-rust-windows-x64-setup.exe)**

[Портативный ZIP](https://github.com/ZxcPap14/yandex-music-rust/releases/latest/download/music-rust-windows-x64-portable.zip) ·
[EXE отдельно](https://github.com/ZxcPap14/yandex-music-rust/releases/latest/download/music-rust.exe) ·
[SHA-256](https://github.com/ZxcPap14/yandex-music-rust/releases/latest/download/SHA256SUMS.txt) ·
[Все релизы](https://github.com/ZxcPap14/yandex-music-rust/releases)

<img src="docs/soundcloud/mockup-pages.png" width="100%" alt="Макеты страниц режимов SoundCloud и YouTube Music">

</div>

---

## Что нового в 1.3.8-sc

- **ВКонтакте — четвёртый сервис** в переключателе (`★ Яндекс | ☁ SC | ▶ YT | VK`): «Моя музыка»
  (лайки через `audio.add`/`audio.delete`), плейлисты, поиск треков, воспроизведение прямых mp3 и
  зашифрованных HLS-потоков (AES-128) через встроенный декодер.
- **Вход во ВКонтакте по QR-коду VK ID** (как в Meridius): нажмите «Войти во ВКонтакте» —
  появится QR-код, отсканируйте его приложением ВКонтакте и подтвердите вход. Если включена защита
  входа, приложение попросит 6-значный код. Сессия (токен, cookie VK ID, профиль) хранится в
  `%APPDATA%\music-rust\vk.json`, токен обновляется через `web_token` раз в 5 минут.
- **Лайк во ВКонтакте = «Моя музыка»**: добавление/удаление трека в библиотеке аккаунта,
  локальный дубль для работы без сети и отображения в «Мне нравится».
- **Установщик и настройки**: компонент «ВКонтакте» в установщике (`vk=` в `services.txt`),
  переключатель сервиса в настройках, настройки аккаунта и сервисов ВКонтакте.

## Что нового в 1.3.7-sc

- **Установщик Windows** с выбором музыкальных сервисов: на странице компонентов можно снять галочки
  с Яндекса, SoundCloud или YouTube Music (хотя бы один сервис обязателен). Выбор применяется при первом
  запуске и дальше меняется в настройках приложения.
- **Лёгкий exe**: `yt-dlp` и `ffmpeg` больше не вшиты в `music-rust.exe`. Они ставятся рядом (`tools\`)
  только вместе с компонентом «YouTube Music»; если компонент не выбирали — доустанавливаются из приложения
  с GitHub (Настройки YouTube Music → «Установить с GitHub») без переустановки.
- **Настройки YouTube Music** в меню профиля: режим подключения («Автоматически», «Напрямую», «Свой прокси»)
  и адрес HTTP-прокси. Применяются сразу для поиска, аудио, видео, обложек и yt-dlp.
- **Сервисы можно скрывать** в настройках: сегменты переключателя, карточки первого запуска и очередь
  показывают только включённые сервисы. Последний включённый сервис выключить нельзя.
- **Обновления прямо в приложении** с GitHub: баннер «Доступна версия …» → «Обновить» скачивает
  `music-rust.exe` нового релиза, сверяет SHA-256 и перезапускается.
- **Прямые запросы YouTube** идут через системный TLS Windows (Schannel), с повторной загрузкой при 403.
- **Воспроизведение SoundCloud и YouTube Music работает без входа в Яндекс Музыку** — плеер больше не требует
  API Яндекса для треков этих сервисов.

## Возможности

- **Четыре сервиса в одном окне**: Яндекс Музыка, SoundCloud, YouTube Music и ВКонтакте. Переключение — сегмент в сайдбаре
  или `Ctrl+Shift+S`; музыка и очередь продолжают играть при смене режима.
- **YouTube Music**: поиск и подборки через InnerTube, лайки, исполнители, длительности треков,
  вход через браузер с отдельным профилем, видео-режим 360–1080p, тексты песен LRCLIB, перемотка и
  докачка аудио при обрыве, плавный переход звука между треками.
- **SoundCloud**: поиск, потоковое воспроизведение, лайки, история, плейлисты, исполнители,
  вход в аккаунт без VPN. Дизайн и детали — в [SOUNDCLOUD.md](SOUNDCLOUD.md).
- **ВКонтакте**: «Моя музыка», поиск, плейлисты, лайки, вход по QR-коду VK ID, mp3 и HLS-потоки.
  Без входа доступны локальные лайки.
- **Из оригинала**: «Моя волна», анти-цензура, автомикс, эквалайзер, мини-плеер, быстрые действия
  (`Ctrl+K`), загрузки, вход в Яндекс по коду и вход через браузер.

## Установка (Windows 10/11 x64)

1. Скачайте [установщик](https://github.com/ZxcPap14/yandex-music-rust/releases/latest/download/music-rust-windows-x64-setup.exe)
   и запустите. Права администратора не нужны: приложение ставится в `%LOCALAPPDATA%\Programs\music-rust`.
2. На странице компонентов отметьте нужные сервисы:
   - **Яндекс Музыка** — основной плеер;
   - **SoundCloud** — режим SoundCloud;
   - **YouTube Music** — вместе с ним ставятся `yt-dlp` и `ffmpeg` (`tools\yt-dlp.exe`, `tools\ffmpeg.exe`);
   - **ВКонтакте** — режим VK Музыки (вход выполняется уже в приложении).
3. Запустите приложение. Если Яндекс не нужен, на экране входа можно пропустить его и открыть
   SoundCloud или YouTube Music.

Портативная сборка: распакуйте `music-rust-windows-x64-portable.zip` и запустите `music-rust.exe`.
Утилиты YouTube Music в неё не входят — их можно доустановить из настроек YouTube Music.

### Если YouTube Music не ставили в установщике

Ничего переустанавливать не нужно: откройте меню профиля YouTube Music → **«Настройки YouTube Music»** →
блок **«Утилиты YouTube Music»** → **«Установить с GitHub»** (около 53 МБ). Утилиты сохраняются в
`%LOCALAPPDATA%\music-rust\tools` и подхватываются сразу, без перезапуска.

## Настройки YouTube Music

Меню профиля YouTube Music → **«Настройки YouTube Music»**:

- **Подключение**: «Автоматически» (напрямую, а при сбое — через локальный прокси `127.0.0.1:12334`,
  если он запущен), «Напрямую» (для zapret/обычного подключения) или «Свой прокси» с адресом HTTP-прокси.
- **Утилиты YouTube Music**: статус `yt-dlp`/`ffmpeg` и установка/переустановка с GitHub.
- **Сервисы**: включение и скрытие Яндекс Музыки, SoundCloud и YouTube Music.

## Обновления

Приложение раз в 30 минут проверяет последний релиз на GitHub (`ZxcPap14/yandex-music-rust`) и показывает
баннер «Доступна версия …» с кнопкой **«Обновить»**. Кнопка скачивает `music-rust.exe`, сверяет SHA-256
и заменяет файл на диске с перезапуском (установка из установщика обновляется без переустановки;
папка `tools\` и настройки не трогаются). Проверку можно выключить в настройках.

## Сборка из исходников

Нужны Rust 1.92+ (MSVC), Visual Studio Build Tools с **Desktop development with C++**, Windows SDK
и [Inno Setup 7](https://jrsoftware.org/isinfo.php) (6.3+ тоже подойдёт) для установщика.

```powershell
cargo build --release --bin music-rust
cargo test --release --bin music-rust

# установщик (tools раскладываются из assets\tools\*.zlib)
powershell -ExecutionPolicy Bypass -File packaging\windows\build-installer.ps1
```

Результат установщика — `target\installer\music-rust-windows-x64-setup.exe`.
Подробности — [packaging/windows/README.md](packaging/windows/README.md) и [assets/tools/README.md](assets/tools/README.md).

## Благодарности и лицензия

Оригинальный проект — [rnqg/yandex-music-rust](https://github.com/rnqg/yandex-music-rust)
(независимый некоммерческий плеер; Яндекс Музыка и её товарные знаки принадлежат правообладателям).
Код распространяется по [GPL-3.0](LICENSE); уведомления об авторских правах — в [NOTICE](NOTICE).
