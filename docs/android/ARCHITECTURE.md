# Порт Яндекс Музыка Rust на Android (APK) — архитектура и план

Статус: **план и макет** (`docs/android/mockup.html`, `mockup.png`). Код приложения под Android ещё не менялся.
Цель: тот же Rust-плеер на телефоне — **4 сервиса** (Яндекс Музыка, SoundCloud, YouTube Music, ВКонтакте)
и **анти-цензура Яндекса** без изменений; без Electron и WebView-обёртки, один процесс, минимум батареи.

## 0. Референсы: готовые Rust-клиенты Яндекс Музыки

Разобраны (клоны в `%TEMP%\opencode\refs`):

| Проект                                        | Лицензия                                            | Что это                                                                                                                                                                                                                               | Что берём                                                                                                                                                                                                               |
| --------------------------------------------- | --------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **SpolzerMod/yamusic-rs** (596★, 1.3 МБ кода) | GPL-3.0 — как у нас (`GPL-3.0-only`), код совместим | Rust + Slint 1.19, Windows/Linux/**Android**; ядро `yamusic-core` без UI; Android уже собран: `android/` — отдельный крейт (`cdylib` + `NativeActivity`), `MediaService.java`, `build.ps1` без Gradle, 6 `.slint`-файлов, APK 12,5 МБ | **Основной референс порта.** §3–§5, §8 ниже — его проверенные решения. Дизайн = официальное приложение: чёрный фон, жёлтый `#ff0`, мини-плеер 56 dp, пилюли 72×48, вкладки 64 dp + safe-area, рельс на планшете ≥600 dp |
| **aeviww/yandex-music-client** (mashiro, 22★) | GPL-3.0                                             | Tauri 2 + Vue 3; Rust-бэкенд: API, тексты (LRCLIB, Genius, textyl, lyrics.ovh), Ynison, «вместе» (relay + ed25519)                                                                                                                    | Идеи и куски Rust по текстам/API; фронт Vue не берём                                                                                                                                                                    |
| **okhsunrog/yamu** (3★)                       | Apache-2.0 (не совместима с GPL при копировании)    | асинхронный API-клиент `yamu`                                                                                                                                                                                                         | Только сверка эндпоинтов, код не копировать                                                                                                                                                                             |
| **vyfor/yandex-music-rs** (15★)               | MIT                                                 | обёртка API `yandex-music`                                                                                                                                                                                                            | Сверка моделей; зависимость не нужна — свой `api.rs` уже есть                                                                                                                                                           |
| **KEI1N/ymplayer** (5★)                       | без лицензии                                        | TUI ratatui + libmpv                                                                                                                                                                                                                  | Брать нельзя; не нужен                                                                                                                                                                                                  |

Из yamusic-rs можно переносить код напрямую с указанием авторства (обе GPL-3.0-only):
`android/build.ps1`, `android/src/sys.rs` (JNI), `android/src/media.rs` + `MediaService.java`,
приём ресемплинга `crates/core/src/audio/output.rs` (rubato sinc + `set_device_rate`),
структуру и метрики `android/ui/*.slint`.

## 1. Ограничения

- Язык — Rust (как на ПК), UI — Slint 1.18; Kotlin допускается только тонким слоем ради системных
  компонентов Android (foreground service, MediaSession, audio focus) — ~150 строк.
- Android 8.0+ (`minSdk 26`), `targetSdk 35`; основная ABI — `arm64-v8a` (+ `x86_64` для эмулятора,
  `armeabi-v7a` опционально).
- Никаких серверов-посредников: те же прямые API, что на ПК (Яндекс, SoundCloud, VK, InnerTube YT,
  LRCLIB, каталог анти-цензуры).
- Десктоп продолжает собираться и выпускаться как сейчас: правки этапа 0 не ломают `music-rust.exe`.

## 2. Что уже переносимо как есть

| Модуль                                                                                                                           | Размер          | Роль                                                                                | Готовность к Android                                                                                                                                                      |
| -------------------------------------------------------------------------------------------------------------------------------- | --------------- | ----------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `src/api.rs`                                                                                                                     | 98 КБ           | Яндекс API, треки, «Моя волна»                                                      | HTTP + serde, переносится                                                                                                                                                 |
| `src/auth.rs`, `src/yandex_id.rs`                                                                                                | 10 + 12 КБ      | вход Яндекс (код/браузер)                                                           | браузер через `open_url` (Intent), переносится                                                                                                                            |
| `src/anticensor.rs`, `src/anticensor/catalog.rs`                                                                                 | 21 + 19 КБ      | подмена явных треков чистыми записями, LRCLIB-тексты                                | переносится; кэш в `config::cache_dir()`                                                                                                                                  |
| `src/sc.rs`                                                                                                                      | 76 КБ           | SoundCloud: API, поток, лайки, плейлисты                                            | переносится; вход через браузер + буфер/ссылка                                                                                                                            |
| `src/vk.rs`, `src/vk_stream.rs`                                                                                                  | 50 + 20 КБ      | VK ID QR-вход, cookie-сессия, `web_token`, audio API, HLS AES-128 + MPEG-TS, mp3    | переносится целиком (QR рисуется крейтом `qrcode` в Rust)                                                                                                                 |
| `src/player.rs`                                                                                                                  | 141 КБ          | движок: очередь, кроссфейд, EQ, префетч, повторы, антицензура, история              | логика переносится; меняется только вывод звука и фон                                                                                                                     |
| `src/crossfade/*`                                                                                                                | 70 КБ           | классический кроссфейд (DSP на Rust)                                                | переносится; `models.rs` (ONNX `ort`) на Android выключен                                                                                                                 |
| `src/yt.rs`, `src/yt_stream.rs`, `src/yt_login.rs`                                                                               | 102 КБ          | YouTube Music                                                                       | поиск/каталог через InnerTube уже на Rust; `info()` и запасной поиск — `yt-dlp.exe`, видео — `ffmpeg.exe`, вход — Chrome DevTools + `reg.exe` — **нужна замена** (см. §5) |
| `src/stream.rs`, `flac.rs`, `audio_decoder.rs`, `eq.rs`, `net.rs`, `images.rs`, `tags.rs`, `history.rs`, `i18n.rs`, `palette.rs` | —               | поток, декодеры, сеть, кэш картинок                                                 | переносятся                                                                                                                                                               |
| `src/config.rs`, `src/sys/{windows,linux,macos}.rs`                                                                              | 19 + 35 КБ      | настройки, пути, один экземпляр, `open_url`                                         | нужен `sys/android.rs`                                                                                                                                                    |
| `src/gui.rs` + `ui/*.slint`                                                                                                      | 243 КБ + 590 КБ | десктопное окно 1280×800: сайдбар, мини-плеер, трей, видео                          | новый мобильный UI-слой, общие обработчики                                                                                                                                |
| `discord.rs`, `tray.rs`, `update.rs`, `secret.rs`, `souvlaki`, `mpris.rs`, `gui/yt_video.rs`                                     | —               | Discord RPC, трей, автообновление exe, связка ключей, медиа-клавиши, WebView2-видео | только десктоп                                                                                                                                                            |

Крейты для Android уже лежат в локальном кэше cargo: `i-slint-backend-android-activity-1.18.1`,
`android-activity-0.6.1`, `ndk-0.9.0`, `jni-0.22`, `oboe-0.6.1`, `cpal-0.15.3`, `wgpu-core-deps-*`.

## 3. Целевая архитектура

Один пакет Rust, два UI-корня, платформенные швы; ядро не переписывается.

```
music-rust/
  src/lib.rs            все модули (ядро + gui); отсюда же android_main для Android
  src/main.rs           тонкий запуск десктопа (как сейчас)
  src/sys/android.rs    пути, буфер обмена, open_url, инсеты, жизненный цикл
  src/platform/...      швы платформы: звук, медиа-сессия, уведомления, буфер
  src/gui_mobile/...    обработчики мобильного корня (или ветка в gui.rs по cfg)
  ui/common/...         theme, widgets, rows, service-switch, state (общие)
  ui/desktop/...        текущие 25 .slint (как есть)
  ui/mobile/...         новый мобильный корень Slint
  android/...           Gradle-обвязка, манифест, иконки, Kotlin-сервис
```

- **lib.rs + android_main.** `src/lib.rs` объявляет все модули; `src/main.rs` вызывает
  `music_rust::run_desktop()`. Крейт собирается и как `bin` (десктоп), и как `cdylib`
  (`libmusic_rust.so`): `#[no_mangle] extern "C" fn android_main(app: slint::android::AndroidApp)`
  заводит `android-activity` и Slint-бэкенд `android-activity-06`. В yamusic-rs это проверено:
  `android/` — отдельный крейт с `crate-type = ["cdylib"]`, `NativeActivity` в манифесте
  (`android.app.lib_name`), `slint::android::init_with_event_listener(app, on_lifecycle)`
  (Slint ставит платформу раз на процесс; повторный `android_main` → выход), рядом с `.so`
  в APK лежит `libc++_shared.so` из NDK.
- **Cargo по платформам.** Десктоп: `slint` с `backend-winit` + `renderer-skia` (+ wgpu на Windows/macOS),
  `arboard`, `souvlaki`, `windows-sys`, `objc2`, `zbus`/mpris. Android: `slint` с
  `backend-android-activity-06` + `renderer-skia`, `android-activity`, `ndk`, `jni`; `ort` и внешние
  `.exe` на Android не собираются/не вызываются. `build.rs`: для Android компилирует `ui/mobile/app.slint`,
  для десктопа — `ui/app.slint`; Windows-ресурсы только под `cfg(windows)`.
- **Звук.** `Engine` уже работает в отдельном потоке и общается каналами. В yamusic-rs
  `rodio 0.20` / `cpal` на Android работает через AAudio — берём их приём: JNI
  `PROPERTY_OUTPUT_SAMPLE_RATE` → `set_device_rate(rate)`, `rubato` windowed-sinc пересчёт
  частоты файла в частоту микшера телефона (cpal на Android сам берёт 44,1 кГц, а микшер
  обычно 48 кГц — без пересчёта система ресемплит быстрым фильтром). `symphonia` + `flac.rs`
  декодируют mp3/aac/m4a/flac как сейчас, кроссфейд/EQ/фейды — сверху без изменений.
  Запасной путь, если cpal не устроит — тонкий трейт `AudioOut` на `oboe 0.6` (AAudio).
- **Фон и медиа.** Kotlin-слой: `MediaService` (~150 строк, как в yamusic-rs) — foreground service
  типа `mediaPlayback`, `MediaSession` + `Callback` (play/pause/next/prev/seek/like), `AudioFocusRequest`
  (при звонке — пауза и возврат), `BroadcastReceiver` `ACTION_AUDIO_BECOMING_NOISY` (выдернули
  наушники → пауза), уведомление с обложкой и действиями like/dislike. JNI: Rust →
  `MediaService.update/hide` из потока с дебаунсом ~150 мс, Kotlin → Rust через
  `register_native_methods` (`action(int)`, `seek(long)`). Без foreground service система убьёт
  воспроизведение при свёрнутой активности.
- **Пути.** `filesDir` (приватная папка приложения) — `config.json`, `sc.json`, `vk.json`, кэш обложек
  и каталога; загрузки — `getExternalFilesDir(Music)` (без разрешений на хранилище), позже опционально
  MediaStore. `sys::config_base/cache_base` уже используются `config.rs`.
- **Сеть/TLS.** `reqwest` + rustls + webpki-roots работает на Android без нативных зависимостей;
  Windows-only ветка `http_tls.rs` (Schannel/native-tls) остаётся под `cfg(windows)`.
- **Платформенные швы** (`sys/android.rs` + `platform`): `open_url` (Intent / Custom Tab), `clipboard`
  (JNI ClipboardManager; на Android 10+ читается только на переднем плане — читаем при возврате в
  приложение + ручная вставка), `media_session`, `notify`, `paths`, `lifecycle`, `insets/scale`.

## 4. Сервисы на Android (сохраняем все 4 + анти-цензуру)

| Сервис            | Вход                                                             | Контент                                                                                                                                                            | Звук                                    | Особенности Android                                                            |
| ----------------- | ---------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------- | ------------------------------------------------------------------------------ |
| **Яндекс Музыка** | код из браузера (как на ПК)                                      | волна, поиск, коллекция, лайки, история, загрузки                                                                                                                  | mp3/flac/AAC (symphonia + flac.rs)      | анти-цензура ON по умолчанию, подмена записей и LRCLIB-тексты                  |
| **SoundCloud**    | OAuth в Custom Tab → возврат → буфер/вставка ссылки              | поиск, лайки, плейлисты, исполнители, история                                                                                                                      | mp3/aac потоком                         | DataDome не трогаем, как на ПК                                                 |
| **ВКонтакте**     | VK ID QR в приложении + «Открыть в браузере» + 6-значный код 2FA | «Моя музыка», плейлисты, поиск, лайки                                                                                                                              | mp3 + HLS (AES-128-CBC, MPEG-TS демукс) | на одном телефоне QR не отсканировать — кнопка открывает `auth_url` в браузере |
| **YouTube Music** | v1 — без входа (поиск/воспроизведение публичного)                | поиск/каталог InnerTube уже на Rust                                                                                                                                | m4a itag 140 напрямую (reqwest)         | `yt-dlp`/`ffmpeg`/Chrome-dev не работают — см. §5; видео и вход YT — после v1  |
| **Анти-цензура**  | —                                                                | `anticensor.rs` + `catalog.rs` без изменений; тумблер в мобильных настройках; каталог/тексты кэшируются; работает для Яндекс-треков и LRCLIB-текстов всех сервисов |                                         |                                                                                |

## 5. YouTube Music без внешних утилит

Сейчас `yt::info()` запускает `yt-dlp -J` только чтобы получить прямые URL (аудио itag 140 и видео),
запасной поиск — flat-playlist `yt-dlp`; `ffmpeg` нужен только видео-режиму, `yt_login` — Chrome
с remote debugging и `reg.exe`. На Android этого нет. План:

1. `info()` → прямой запрос InnerTube `youtubei/v1/player` (клиент `ANDROID_VR`/`IOS`) в Rust;
2. расшифровка `n`-параметра (JS-регулярка плеера / известный алгоритм) и выбор itag 140 (m4a, AAC);
3. аудио — тем же `reqwest`-потоком, что уже используется; декодер — symphonia;
4. поиск — уже существующий InnerTube-путь (line 255 `src/yt.rs`), запасной yt-dlp-путь под `cfg(desktop)`;
5. видео-режим, вход YT (лайки/плейлисты) — вне v1.

Десктоп продолжает пользоваться `yt-dlp` (как запасной путь), Android — только Rust-путём.

## 6. Мобильный UI (сделан макет)

Макет — `docs/android/mockup.html` (рендер `docs/android/mockup.png`): 6 экранов 360×780 dp.
Визуальный язык — как в официальном приложении и yamusic-rs: чёрный фон `#000`, жёлтый `#ff0`,
карточки `#1f1f1f` / `#ffffff14`, круглые кнопки, мини-плеер 56 dp, активная пилюля с белой
рамкой 2 px. Метрики сняты с yamusic-rs (`android/ui/player.slint`, `pages.slint`):
мини-плеер 56 dp radius 16 с заливкой прогресса фоном, пилюли 72×48 radius 24, вкладки 64 dp +
safe-area.bottom, обложка плеера ~268–288 dp, шрифты YS Text / YS Music Headline (или системный).

- Корень `ui/mobile/app.slint`: `AppWindow` портрет, safe-area (статус-бар/жестовая навигация),
  **нижние вкладки** 64 dp: Главная · Поиск · Библиотека · Настройки, **мини-плеер** над вкладками,
  **полноэкранный плеер** (шторка снизу вверх: обложка, прогресс, транспорт, лайк, текст, EQ,
  кроссфейд, анти-цензура), **чипы сервисов** вверху Главной
  (`★ Яндекс | ☁ SC | ▶ YT | VK`) вместо сайдбара — тот же `service-select`.
- Переиспользуем `state.slint` (глобал `App`), `theme.slint`, `widgets.slint`, `rows.slint`,
  `service-switch.slint`; страницы переписываются под 360–430 dp (списки, сетка 2 колонки, поиск,
  плейлист/исполнитель, VK QR-вход, настройки с тумблерами сервисов и анти-цензуры).
  В yamusic-rs это 6 файлов `android/ui/*.slint` (~183 КБ) — их структуру можно взять за основу,
  заменив нашу навигацию на 4 сервиса.
- Планшет/ландшафт: при ширине ≥600 dp — левый рельс иконок 80 dp и широкие карточки (как у
  yamusic-rs `rail`), контент по центру до ~680 dp.
- Системная «Назад»: закрыть шторку/поиск → вкладка Главная → выход; воспроизведение продолжается.
- Акценты сервисов (жёлтый/оранжевый/красный/синий) сохраняются; тач-цели ≥ 48 dp, шрифты ≥ 12 sp.

## 7. Этапы

| Этап                         | Содержание                                                                                                                                                                                                                                                                                                                | Готово, когда                                                                     |
| ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------- |
| **0. Швы архитектуры**       | `src/lib.rs` + тонкий `main.rs`; `sys/android.rs` + `platform`-швы; cfg-аудит (windows-only из общего кода); `build.rs` выбирает корень Slint; целевые зависимости Cargo                                                                                                                                                  | `cargo test --release` — все 148 тестов, установщик Windows собирается как раньше |
| **1. Каркас APK + звук**     | `android/` по образцу yamusic-rs: `build.ps1` без Gradle (aapt2/javac/d8/zipalign/apksigner), `NativeActivity`, `android_main` + Slint `backend-android-activity-06`, NDK r30, `libc++_shared.so`; спайк звука: mp3 из памяти → звук с ресемплингом под частоту устройства; `MediaService.java` + JNI, фон + MediaSession | APK ставится, играет mp3, звук не пропадает при свёрнутой активности              |
| **2. Яндекс + ядро**         | config/storage, вход, коллекция/волна/поиск, плеер (EQ, классический кроссфейд, префетч, повторы), анти-цензура, тексты, история, загрузки; FGS/MediaSession/фокус/наушники                                                                                                                                               | Яндекс-сценарий целиком в фоне; анти-цензура подменяет явный трек                 |
| **3. VK и SoundCloud**       | VK: QR-вход (+ браузер + 2FA), «Моя музыка», плейлисты, поиск, лайки, HLS; SC: поиск, поток, лайки, вход                                                                                                                                                                                                                  | все 4 сервиса переключаются, VK HLS играет                                        |
| **4. YouTube Music на Rust** | InnerTube `player` + `n`-sig, прямой m4a; поиск/каталог уже есть                                                                                                                                                                                                                                                          | YT-трек играет без yt-dlp/ffmpeg                                                  |
| **5. Полировка и релиз**     | планшет/ландшафт (2 панели), батарея/сеть, размер APK, подпись, APK в GitHub Releases, README/AGENTS, скриншоты                                                                                                                                                                                                           | подписанный APK в релизе, проверен на реальном телефоне                           |

## 8. Сборка и релиз

Проверенная схема yamusic-rs — **без Gradle и Android Studio**:

- Инструменты: JDK 17 (`javac --release 11`, `keytool`, `apksigner`), Android SDK (platform 35,
  build-tools 35, platform-tools для `adb`), NDK r30+ (Skia из Slint 1.19 собрана под libc++ r30;
  для 1.18 проверить r27+, в APK класть `libc++_shared.so` из NDK), `rustup target add
aarch64-linux-android x86_64-linux-android`, `cargo` (без `cargo-ndk`: `CC_*`, `AR_*`,
  `CARGO_TARGET_*_LINKER` на clang из NDK).
- `android/build.ps1 -Abi arm64-v8a [-Fast] [-Install]`: `cargo build --target ... --profile release|fast`
  → `aapt2 compile/link` манифеста и `res/` → `javac` для `MediaService.java` → `d8 --min-api 26`
  → застегнуть `classes.dex` + `lib/<abi>/*.so` + `AndroidManifest.xml` в APK → `zipalign` →
  `apksigner` (debug-keystore для теста, release-keystore для релиза).
- `CARGO_TARGET_DIR` — на латинском пути без проблемных символов (`D:\cargo-target\music-rust`):
  `skia-bindings` качает бинарники через curl и падает на кириллице в пути (у yamusic-rs путь
  `D:\ai test\...` содержит пробел — для curl ок, но проверить первым же шагом).
- Манифест: package `ru.zxcpap14.musicrust`, `minSdk 26`, `targetSdk 35`, `launchMode=singleTask`;
  `NativeActivity` с `android.app.lib_name=music_rust`, `extractNativeLibs=true`;
  разрешения: `INTERNET`, `ACCESS_NETWORK_STATE`, `WAKE_LOCK`, `FOREGROUND_SERVICE`,
  `FOREGROUND_SERVICE_MEDIA_PLAYBACK`, `POST_NOTIFICATIONS`; `usesCleartextTraffic=false`;
  сервис `.MediaService` с `foregroundServiceType=mediaPlayback`.
- Собирать можно на основном ПК или на NUC (Windows + SDK/NDK). Артефакт
  `music-rust-android-arm64.apk` (~15–35 МБ; yamusic-rs на Slint 1.19 = 12,5 МБ).
- Обновления: проверка последнего GitHub Release (asset `*.apk`); установка через
  `PackageInstaller`/FileProvider — во v2, в v1 — ссылка на релиз.

## 9. Проверка

- Ядро: `cargo test --release --lib` на ПК — существующие 148 тестов (включая VK, анти-цензуру, плеер)
  плюс новые (разбор InnerTube, cookie, пути).
- Android-сценарии на реальном устройстве: 4 сервиса и переключение; входы (Яндекс, VK QR/браузер,
  SC); фон 10+ минут с погашенным экраном; звонок/пауза; выдернуть наушники; Wi-Fi ↔ LTE; поворот и
  планшет; анти-цензура на явном треке; VK HLS.
- Визуальная проверка: `adb exec-out screencap -p` на каждом этапе.

## 10. Риски

| Риск                                    | Что делаем                                                                                                                                     |
| --------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| Slint Android-бэкенд молодой (1.18)     | уже проверен в yamusic-rs (Slint 1.19, Android 8+, arm64) — риск низкий; при проблемах зафиксировать версию 1.19 как у них                     |
| cpal/rodio на Android (AAudio, фон)     | проверено в yamusic-rs; берём их `audio/output.rs` (rubato sinc + `set_device_rate`); запасной путь — прямой `oboe 0.6` через трейт `AudioOut` |
| YouTube: смена InnerTube/`n`-sig        | изолировать в `yt.rs`, кэш URL на 3 ч, при поломке YT просто временно недоступен (остальные 3 сервиса живы)                                    |
| VK QR на одном телефоне                 | кнопка «Открыть в браузере» (`auth_url`) + 2FA-код                                                                                             |
| SoundCloud: буфер обмена на Android 10+ | читаем буфер на resume + поле ручной вставки ссылки                                                                                            |
| ONNX-кроссфейд (advanced)               | на Android v1 выключен, классический кроссфейд остаётся; позже — `onnxruntime` .so для arm64                                                   |
| OEM-агрессивное энергосбережение        | foreground service + запрос исключения из оптимизации батареи при первом запуске                                                               |
| Размер APK                              | Skia + Rust дают ~25–35 МБ на arm64; ORT и модели не ставим                                                                                    |
