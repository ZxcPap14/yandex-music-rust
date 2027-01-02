# AGENTS.md — yandex-music-rust (ветка `sc`)

Личный Windows-форк Яндекс Музыки Rust (Яндекс Музыка + SoundCloud + YouTube Music + ВКонтакте).
Проект живёт в `D:\ai test\yandex-music-rust`; инструменты Rust — в `D:\ai test\rustup` и `D:\ai test\cargo`.

## Сборка и тесты

```powershell
$env:RUSTUP_HOME='D:\ai test\rustup'; $env:CARGO_HOME='D:\ai test\cargo'
& 'D:\ai test\cargo\bin\cargo.exe' build --release --bin music-rust    # ~5 мин, exe ~62 МБ
& 'D:\ai test\cargo\bin\cargo.exe' test --release --bin music-rust     # ~5 мин, 140+ тестов (с VK ~160)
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
- Компоненты `service_yandex` / `service_soundcloud` / `service_youtube` / `service_vk` пишут `services.txt`
  рядом с exe (`yandex=`, `soundcloud=`, `youtube=`, `vk=`); при первом запуске приложение применяет его
  (если `services_initialized == false`).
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
- Автопроверка: десктоп — `gui.rs::start_updates` (USB-поток: 10 с после старта, затем раз в `POLL`=30 мин, если `ENABLED`
  и не идёт ручная проверка); Android — `gui_mobile.rs`, старт при `cfg.check_updates` + таймер 200 мс раз в `POLL`
  (если не busy и состояние не 1/3/4/5). Ручная: десктоп `update-check` (`ui/account.slint` «Проверить обновления»),
  Android `check-updates-now` (`SetRow` в Профиле); при `update-state == 3` тот же тап запускает `update-install`.
  Android: `update_state` 0 idle/1 checking/2 latest/3 available/4 downloading/5 installing/6 error; `Event::UpdateChecked`/
  `UpdateReady`; `update::download_apk` → `cache/updates/music-rust-update.apk` → `sys::install_apk` → `Updater.java`/`ApkProvider.java`.
  Прогресс загрузки APK по событиям не идёт (0% до конца, потом 1.0). Живой тест `live_release_check_works` (ignored):
  `cargo test --release --lib live_release_check_works -- --ignored --nocapture`.
- Десктоп «Мне нравится» (`src/net.rs`): `fetch_likes_progressive` — `api.liked_ids(uid)` → пачки `LIKES_CHUNK=40` через
  `api.tracks` → после каждой пачки обновляет слот `cache_key` и зовёт `notify()` (`gui.rs::refresh_list` подхватывает
  промежуточный `Data::List` с новым `Arc`, перестраивает строки). Остальные ключи — старый `fetch`.
- Версия форка: `Cargo.toml` `version = "X.Y.Z-sc"`, тег релиза `vX.Y.Z-sc`. Для апдейтера новая версия должна
  быть строго больше текущей по первым трём числам. При смене версии править: `Cargo.toml`, `android/Cargo.toml`,
  `android/AndroidManifest.xml` (`versionCode` = X*10000+Y*100+Z, `versionName`).
- Заметки релиза не прогонять через PowerShell-пайпы (`gh | Out-File` ломает UTF-8 — кириллица превращается в мохнатость);
  писать файл Python-ом в UTF-8 и передавать `gh release edit --notes-file`.
- В релизе обязательны ассеты: `music-rust.exe`, `music-rust-windows-x64-setup.exe`,
  `music-rust-windows-x64-portable.zip`, `yt-dlp.exe.zlib`, `ffmpeg.exe.zlib`, `SHA256SUMS.txt`.

- Громкость локального плеера линейная (`sink.set_volume(engine.volume)`): 100% = полная шкала, как в браузере.
  Раньше было `volume²` — на 14% слайдера звук уходил на −34 дБ и в стриме Discord был еле слышен.

## Кроссфейд, обложки и навигация (десктоп)

- `src/crossfade/analysis.rs::plan_pair`: сдвиг входа на «дроп» (`cue`) считается только при `advanced`
  (расширенный автомикс); обычный «Плавный переход» всегда стартует следующий трек с 0:00 — иначе у треков
  с тихим вступлением (VK) пропадали первые 15–30 с.
- Обложки: `src/images.rs` — дисковый кэш сжатых байтов `%APPDATA%\music-rust\cover-cache` (лимит 64 МБ,
  LRU по mtime; `disk::get`/`disk::put`), используется и десктопом, и Android (RAM-кэш `CoverCache` на Android — 12 МБ).
- `src/vk.rs`: `cover_from` перебирает `album.thumb`/`thumb`/`photo` (photo_600/1200/900/450/300/1350/150/200/100/50)
  и `album.image`/`image`/`images`; пустые ответы `users.get`/`groups.getById` больше не кэшируются навсегда.
- Клики в десктопе: `ui/rows.slint` `TrackRow` → `App.row-open-album` / `row-open-artist`; мини-плеер/полноэкранный
  плеер → `open-current-album` / `open-current-artist`. VK: исполнитель → `Page::ScArtist` ключ `vk:{id}|{name}`
  (`main_artists[].id` — 64-битные «артист-сущности» ≥ 1e12: `audio.get` по ним недоступен, треки ищутся по имени
  и фильтруются `artist_id_matches`; фото — из первого трека), альбом (`album_id` = `{owner}_{id}`) → `vkpl:{owner}:{id}`
  (нет альбома — тост); в плеере оба клика для `vk:` тоже ведут в VK-страницы (раньше уходили в Яндекс-альбом → 404).
  Яндекс: открытие альбома ставит `State.focus_track` → `apply_focus` → `App.list-focus` (индекс строки) → `ui/list.slint`
  прокручивает `flick` и мягко подсвечивает строку (`opacity` 650 мс; Rust сбрасывает через 2.6 с).
- `src/config.rs`: `last_routes: [String; 4]` («page|key» для [Яндекс, SC, YT, VK]); `navigate` сохраняет, старт и
  `set_service` восстанавливают (только своя страница для каждого сервиса).
- Настройки SC/VK/YT: `PlaybackSettingsCard` (Плавный переход + 3/6/9/12/24 с, Расширенный автомикс, Статус в Discord),
  `CacheCard` («Очистить кэш», `sc-cache-info`/`sc-has-cache`/`sc-clear-cache`); счётчики профиля `App.sc-profile-stats`
  (SC: `sc::me()`, VK: `vk::my_music()` + `vk::playlists()`, формат «N треков · M плейлистов»).
  В Яндекс-`SettingsPage` (`ui/account.slint`) «Выйти из аккаунта» — в самом низу.
- Визуал SC/VK/YT: `ui/sc.slint` на токенах `Theme` (светлая/тёмная тема), контент-панель всех сервисов —
  `Theme.background-color-primary-enabled-content` (`ui/app.slint`), навбары `ScNavLink`/`ColItem` как `NavLink`/пины Яндекса,
  заголовки `YS Music Headline` 32/24, кнопки жёлтые (`controls-color-primary-default-enabled`), тумблеры как в настройках Яндекса.

## ВКонтакте (сервис 3)

- `src/vk.rs`: вход через VK ID по QR-коду (как в Meridius, Electron-клиент): `GET https://id.vk.ru/auth`
  (`window.init` → `auth.host_app_id`/`anonymous_token`) → `auth.getAuthCode` (QR `auth_url`, кодируется
  крейтом `qrcode`) → опрос `auth.checkAuthCode` каждые 3 с (status 0 — ждём, 5 — нужен код 2FA,
  2 — успех) → `auth.validateAuthCode` при коде → `login.vk.ru/?act=connect_code_auth` → переход на
  `next_step_url` с cookie-банкой → `login.vk.ru/?act=web_token` (`app_id=6287487`) → `access_token`
  и профиль (`users.get`). Сессия: `%APPDATA%\music-rust\vk.json` (токен, cookie VK ID, user_id,
  имя, аватар — plaintext, как `sc.json`). Токен обновляется через `web_token` каждые 300 с
  (`TOKEN_REFRESH_SECS`, `token_at`). API: `POST https://api.vk.ru/method/{method}`, `v=5.258`,
  Android UA `VKAndroidApp/9.2.0-24200 (Android 11; SDK 30; arm64-v8a; Xiaomi M2003J15SC; ru; 2340x1080)`.
  Id треков `vk:{owner_id}_{audio_id}[_{access_key}]`, плейлистов `vkpl:{owner}_{id}[:{access_key}]`,
  «Моя музыка» — `vk:my`. Лайк = `audio.add`/`audio.delete` (библиотека аккаунта) + локальный дубль в `sc.json`.
- `src/vk_stream.rs`: прямые mp3 или HLS (master → variant m3u8, AES-128-CBC, MPEG-TS демукс PAT/PMT/PES),
  поток в `stream::Buf::streaming` и дисковый кэш `vk_{id}`.
- Навбар `VkNavbar` и `VkSettingsPage` в `ui/sc.slint`; страницы переиспользуют `Sc*` с ветками `App.service == 3`;
  `ScLoginPage` параметризована по сервису (QR-код, поле 6-значного кода, статус).
- `liked_ids()` в `src/sc.rs` маппит `vk:` → `sc:vk:`; `sync_vk_likes` обновляет локальный кэш.

## Яндекс Станция (пульт, десктоп)

- `src/station.rs` (только не-Android): локальный протокол Glagol — `GET https://quasar.yandex.net/glagol/device_list`
  (`Authorization: OAuth <токен>`) → колонки аккаунта (id, имя, IP, порт 1961, PEM-сертификат);
  `GET /glagol/token?device_id=&platform=` → JWT; `wss://<ip>:<port>` с пиннингом PEM из `device_list`
  (rustls + ring, `StationCertVerifier`), JSON `{conversationToken, id, sentTime, payload}`.
  Команды: `ping` (раз в 4 с), `play`, `stop` (пауза), `next`, `prev`, `rewind` (position, сек),
  `setVolume` (0..1), `playMusic` (id, type=track, offset). Состояние — `state.playing/volume/playerState.{id,title,subtitle,duration,progress}`.
- Вход в аккаунт: `src/auth.rs` `device_code()` **без `scope`** — иначе OAuth выдаёт узкий токен и `glagol` отвечает 403.
  Уже вошедшим нужно один раз выйти и войти заново (в диалоге показывается `station::NEEDS_RELOGIN`).
- UI: `ui/station.slint` `StationDialog` (`App.station-open`) — поиск колонок, список, состояние, play/pause,
  prev/next, прогресс, громкость, «Вернуть сюда», «Отключить пульт». Открывается из «Настройки → Яндекс Станция»
  (`App.setting("station")` → `station_discover()`). В плеер-баре кнопка-наушники (`Icons.headphones`, ширина окна ≥ 860px,
  видна всегда при `!App.logged-out`): `App.station-active` (звук на колонке) — зелёные/жёлтые, клик
  `App.station-return()`; не активно — серые, клик `App.station-switch()` (вернуть звук на колонку; без сохранённой
  колонки открывает диалог поиска). Метаданные трека
  колонки (`station_track`) дают исполнителя, лайк, цвет, большую обложку в полноэкранном плеере (`load_cover_big`
  берёт `station_track`, когда пульт активен) и текст песни (`sync_lyrics`/`sync_lyric_timer` берут трек и позицию
  из Станции при `App.station-active`).
- Пока пульт активен (`Ctx::sync_station` в `sync_player`): UI показывает состояние колонки, `play-pause/next/prev/seek/set-volume`
  уходят на колонку, клики по трекам — `RemoteCmd::PlayTrack` (`Ctx::station_play` в `play_tracks`, `play_list`,
  `resolve_list`, `on_play_result`, `quick_actions`), локальный звук глушится; волны при активном пульте — тост
  (`station_blocks_local`). «Вернуть сюда» (`station_return`): `stop` + отключение, локальный трек через `api.tracks`
  - `PlayList` + отложенный `Seek` (`station_resume`); `station_id`/`station_name` в конфиге сохраняются (для серых
    наушников), «Отключить пульт» (`station_disconnect`) их очищает. Конфиг: `station_id`, `station_name`
    (при запуске `on_ready` всегда запускает `station::discover` и парится: сохранённая колонка, иначе единственная локальная).

## Android-порт (`android/`, `docs/android/`)

План и макет: `docs/android/ARCHITECTURE.md`, `docs/android/mockup.html`; мобильная версия 2 — контракт `docs/android/mobile-v2.md`
(модель навигации, пропсы/колбэки, события, обновления, владение файлами, чек-лист проверки).

- Сборка разрешена и локально на главном ПК: `powershell -File android\build.ps1 -Abi x86_64|arm64-v8a` (или `-Install`).
  Локальное окружение: `ANDROID_HOME=D:\Program_\Android\sdk`, NDK `27.2.12479018`, build-tools `35.0.0`, `platforms;android-35`,
  JDK `C:\Users\zxcPap14\jdk21\jdk-21.0.13+9`, rustup `D:\ai test\rustup`, cargo `D:\ai test\cargo`,
  `CARGO_TARGET_DIR` по умолчанию `%TEMP%\opencode\cargo-target\music-rust-android`; инкрементальная сборка ~3 мин.
  Сборка на NUC (`192.168.0.14`) тоже работает (скрипт `D:\logs\android-build-run.ps1`).
- Синхронизация исходников: `robocopy 'D:\ai test\yandex-music-rust' '\\192.168.0.14\D$\projects\yandex-music-rust' /MIR /XD target .git logs android\target`
  (не удалять `android\target` на NUC — там кеш сборки; после сборки можно забрать `Cargo.lock`).
- Сборка на NUC идёт скриптом `D:\logs\android-build-run.ps1` (пишет `D:\logs\android-build.log` и `D:\logs\android-build.done` с `exit=… minutes=…`);
  сам `android\build.ps1` без Gradle: `aapt2` + `javac`/`d8` + `zipalign` + `apksigner`, debug-keystore `%ANDROID_USER_HOME%\debug.keystore`.
  `ANDROID_HOME`/`JAVA_HOME`/`RUSTUP_HOME`/`CARGO_HOME` задаются в `android\build.ps1`, если не заданы.
  Подпись — debug-keystore `%USERPROFILE%\.android\debug.keystore` (pass `android`): она должна быть ОДНОЙ на всех машинах,
  иначе `INSTALL_FAILED_UPDATE_INCOMPATIBLE` и не встанет обновление поверх; копия с главного ПК лежит на NUC
  (`C:\Users\zxc1\.android\debug.keystore`, SHA-256 сертификата `fb08f5c7…`); переподписать готовый APK можно
  `apksigner.bat sign --v1-signing-enabled true --ks <keystore> --ks-pass pass:android --out out.apk in.apk`.
- APK: `%TEMP%\opencode\cargo-target\music-rust-android\apk\music-rust-android-<abi>.apk` (папка `apk` внутри `CARGO_TARGET_DIR`); `adb install -r` (`-Install` у `build.ps1`).
- `build.rs` на Android компилирует `ui/mobile/app.slint` (десктоп — `ui/app.slint`); `src/lib.rs` объявляет все модули,
  `src/main.rs` — тонкий вход десктопа, `android/src/lib.rs` экспортирует `android_main`; `src/gui_mobile.rs` — мобильное окно;
  `src/sys/android.rs` — пути/Intent/буфер/высота статус-бара через JNI.
- Шторка/экран блокировки: `android/java/ru/zxcpap14/musicrust/MediaService.java` (foreground service `mediaPlayback`,
  `MediaSession`, уведомление, audio focus, becoming noisy, разрешение POST_NOTIFICATIONS на 13+) + `src/media_android.rs`
  (JNI-мост, нативные `action`/`seek`, дебаунс-поток, обложка через `images::cover_bytes`).
- Мобильный UI v2 (`ui/mobile/theme.slint` + `ui/mobile/app.slint` + `src/gui_mobile.rs`): сервис-центричные страницы
  (id сервисов 0 Яндекс / 1 SoundCloud / 2 YouTube Music / 3 ВКонтакте, акценты #ffdb4d / #ff5500 / #ff0000 / #0077ff),
  вкладки 0 Главная (Я: колесо волны; SC: wave-карточка + жанры; YT: сетка карточек; VK: «Моя музыка»), 1 Поиск (вкладки
  Треки/Исполнители/Альбомы/Плейлисты по сервису), 2 Коллекция, 3 Профиль (блок «Обновления» с версией и «Проверить обновления»).
  Шторка выбора сервиса, страница исполнителя для всех сервисов (сначала «Популярные треки ›» → под-страница всех треков,
  затем «Альбомы»; тап по строке сразу играет трек, без перехода к артисту), контекстное меню «⋮» (у строк треков главной/поиска/под-экрана/
  артиста и у плеера через `more-toggle` → `open_ctx_menu`: `ctx_*`-пропсы, «Волна по треку / Мне нравится / Добавить в плейлист (шторка
  `ctx-playlists` → `Event::CtxPlaylists` → `CtxAddDone`) / К исполнителю / К альбому»).
  Свайп плеера вниз закрывает его из обложки, верхней плашки, пустого места корпуса (`dragbg` TouchArea, порог 90px, флаг `active`) и из панели
  текста; `Flickable` в плеере `interactive: false`, события идут в TouchArea. Текст песни открывается ТОЛЬКО тапом по нижней пилюле (верхняя
  иконка убрана), тап по строке синхронного текста — seek (`lyric-line-clicked`); свайп по строкам — ручной скролл/сброс плеера вниз.
  Обложка плеера: вертикальный свайп вниз = закрыть, горизонтальный = next/prev. Колесо: `pos = root.wheel-center - drag-cards`
  (чистая привязка, без ручного `wc`), `wdrag` пишет `drag-cards`, на отпускании `round()` + `wheel-changed` — колесо всегда по центру.
  Обложка на главной Яндекса: свайп влево/вправо = next/prev (`dx` от 60px), тап = открыть плеер (порог 60px: `input swipe` быстрее 300мс может не успеть).
  z-порядок: страницы (`home-bg` — адаптивный фон с `animate background 900ms`) → нижние вкладки → под-экраны (плейлист/альбом) → артист →
  мини-плеер → плеер → текст/контекст/шторка → тост; мини-плеер виден везде, кроме открытого плеера и корня главной Яндекса
  (`tab==0 && service==0 && !sub-open && !artist-open`).
  Возврат в плеер: `State.return_player` (тап по исполнителю/названию в плеере больше НЕ закрывает плеер: артист открывается поверх, возврат
  возвращает в открытый плеер; из контекстного меню «К исполнителю/К альбому» — так же). Несколько исполнителей: `State.artist_pick` → шторка
  `artists-pick` («Исполнители») → `artists-pick-chosen`. Альбом из названия трека: `track-title-clicked` → `SubRequest::YaAlbum` + `sub-focus`
  (строки по 76px с 412px → `sub-scroll`), для не-Яндекса тост «Альбом недоступен». `Cmd::PlayList`/`Cmd::Jump` в `src/player.rs` снимают паузу.
  «Мне нравится» и другие под-экраны Яндекса: ленивая загрузка — `SubRequest::Likes(0)` в отдельном потоке: `api.liked_ids(uid)` → пачки по
  `SUB_CHUNK=40` через `api.tracks(&chunk)` → `Event::Sub`/`SubAppend`/`SubDone`; окно строк `SUB_WIN=30` (`sub_win_start`/`sub_count`,
  `sub_rows_model`, `rebuild_sub_window`/`update_sub_window` по `get_sub_scroll()`); та же механика `SubRequest::ArtistTracks` для «Популярные треки».
  Текст песни: панель внутри плеера на месте обложки, синхронные строки 32px/700 по центру, `sync-col` `spacing: 0`, строка `preferred+24px`
  (TouchArea покрывает и промежутки): активная белая (`animate color 300ms`), будущие `#ffffff40`, прошлые растворяются; `sync-panel` `animate content-y
320ms ease-in-out` (при `lyrics-manual` — 0ms), ручной скролл `lyrics-manual`, `Timer` 4 с возвращает авто-прокрутку; обычный текст — `Flickable`
  22px/700; ошибка «Текст не найден» серым `#ffffff8c`. Кнопки с защитой от свайпа (cancel click при сдвиге >12px).
  Заголовок волны (`wave_title`): если у `Source::Seed` непустой `header` — он («Моя волна по треку»), иначе «Моя волна»; пилюля режима —
  `wave-lbl.preferred-width + 56px`, внутренний Text `horizontal-stretch: 1` (лейауты с `alignment: stretch`).
  Полноэкранный `player` имеет прозрачный фон + `backdrop` Rectangle с `opacity: 1 - clamp(player.drag-y / 360px, 0, 1)`.
  Диагностика (профиль → «Диагностика», `dim`): `res-mem`/`res-cpu` обновляются раз в 2 с, только пока открыт `tab == 3`
  (`update_resources` в `gui_mobile.rs`): PSS/RSS из `/proc/self/smaps_rollup` (фолбэк `statm`), CPU% — дельта utime+stime
  из `/proc/self/stat` (USER_HZ=100) за интервал. Сверять с `adb shell dumpsys meminfo ru.zxcpap14.musicrust` / `top`.
  Поиск: без Slint-таймера дебаунса (он не перезапускается), `edited`/`accepted` сразу зовут `search-submitted`, Rust-дебаунс 350 мс;
  шапка — чип сервиса + поле ввода (не перекрываются); при уходе с поиска/открытии оверлея фокус снимается (`blur-search()`),
  чтобы Android-клавиатура не висела поверх плеера; `clear_search` теперь при уходе из поиска очищает и модель, и `search-query`.
  Обновления: `src/update.rs` (GitHub release assets `music-rust-android-arm64-v8a.apk` / `-x86_64.apk`, sha256+размер),
  `ApkProvider.java` (ContentProvider `ru.zxcpap14.musicrust.apk`), `Updater.java` (`installApk`), `src/sys/android.rs::install_apk`;
  десктоп — `ui/state.slint` (`update-checking`, `update-status`, `update-check()`), `ui/account.slint` SettingItem «Проверить обновления».
  Лирика: `fetch_lyrics` в `src/gui_mobile.rs` (YT → `yt::caption_lyrics`, SC/VK → `anticensor::public_lyrics(_any)`,
  Яндекс → `Api::lyrics` + публичный фолбэк).
  В Slint 1.18: у `Text` в `VerticalLayout` авто-высота по переносу; позицию активной строки отслеживать через `changed active => lyr-target = self.y`.
- Мобильный UI v1 (история, дизайн повторяет официальный Яндекс Музыка; эталон — `SpolzerMod/yamusic-rs`, исходники APK в `%TEMP%\opencode\refs\yamusic-*\`):
  тёмный фон #000, жёлтый акцент #ffff00, нижние вкладки 0..3 (волна / обзор / коллекция / настройки), полноэкранный плеер
  с фоном по доминирующему цвету обложки, колесо карточек на «Моей волне». `theme.slint` — глобал `T` (top/bg/fg/card/line/strong/accent),
  структуры `MRow`/`MCard`/`MWheel` и векторные иконки; `app.slint` — все экраны (вход, волна, обзор, коллекция, настройки, плейлист, поиск, плеер).
  Сервисы: Яндекс / SC / YouTube / VK чипами на странице списка; вход SC через `sc::begin_login` → браузер → `sc::login_with_url(буфер)`,
  VK через `vk::begin_login`/`poll_login`/`validate_code`; лайки не-яндекса — через `vk::set_like` / `yt::set_like` / `sc::set_like` + `sc::set_local_like`.
  Обложки: `gui_mobile.rs` грузит их сам пулом из 4 потоков (`images::cover_bytes(url, px)` → `decode_cover` → `SharedPixelBuffer` → `Event::Cover`;
  `slint::Image` не Send), кэш `CoverCache` — LRU по байтам (бюджет 12 МБ, ключ = URL, т.е. и размер), сжатые байты
  лежат на диске `cover-cache/` (64 МБ, `images::disk`); неудачная загрузка → `Event::CoverFailed`
  (URL в `failed_covers`, повтор через 30 с, `pending_covers` очищается). Пришедшая обложка точечно подставляется в модели (`patch_cover`),
  а не пересобирает списки. Модели пересобираются по флагам `Dirty` только для видимого экрана (`refresh_visible`), флаги «лайк/играет»
  обновляются точечно (`sync_all_row_flags`); `sync_player` пишет в UI только изменившиеся значения (`Cache` + `set_bool/set_int/set_str`).
  Списки/коллекция кэшируются по сервису (`rows_loaded`+`rows_service`, `cards_loaded`+`cards_service`), повторный вход на вкладку не перезагружает.
  Сырые URI Яндекса (`avatars.mds.yandex.net/...%%`) прогонять через `api::pic(uri, size)`.
  Цвет фона плеера и главной Яндекса — `Event::BgColor { url, color, home }`: один фоновый поток по слоту `bg_slot` (Condvar) берёт обложку 48px,
  считает HSV-взвешенное среднее (вес `sat^2+1`), для серых обложек фолбэк hue 0.62/s 0.14; плеер `hsv(h, clamp(s,0.30,0.85), 0.23)`,
  главная `hsv(h, clamp(s,0.30,0.70), 0.27)` и фон главной — градиент `home-bg → #101014` (55%); в Slint `home-bg`/`backdrop` `animate background` 900/800ms. Обложки грузятся пулом из 4 потоков
  (кэш `CoverCache`, бюджет 12 МБ); `sync_player` толкает прогресс только при сдвиге ≥0.4% (иначе перерисовка 5 раз/с). Замеры на эмуляторе:
  простой ~1.5% CPU / PSS ~90 МБ, воспроизведение на главной ~3–3.5% CPU / ~94 МБ (было 18–25%).
  Настройки «Плеер»: `crossfade` + чипсы 3/6/9/12/24 с (`toggle-crossfade`/`set-crossfade` → `Cmd::Crossfade`), прогресс загрузки APK
  (`download_apk_with_progress` → `update-progress`/`update-detail`) и окно «Что нового» после обновления (`update::save_whats_new`/`read_whats_new`/`clear_whats_new`, `whats-new-open`).
  SoundCloud вход на Android: `sc::begin_login()` открывает `secure.soundcloud.com/authorize` в Chrome (`sys::open_url`), страница грузит JS с
  `secure.sndcdn.com`; если в Chrome первый запуск/не принят диалог уведомлений или разовый сбой SSL (`net_error -101`) — видно белое окно;
  сам URL/страница рабочие (проверено 2026-12-21), флоу: «открыть SoundCloud» → вход → «вставить из буфера» (`sc_url`).
  Колесо волны: `WheelAction::Play(seeds)` → `Cmd::Wave(Source::Wave | Source::Wheel{seeds,title})`, `Album(id)` → `start_sub_album` (страница альбома),
  `Settings` → вкладка настроек; не-«Моя волна» запускается с плашкой режима (`wave-mode` в `app.slint`, крестик → `play-wave()` = сброс на «Мою волну»);
  `SharedWave` на телефоне пока не поддержан (тост). Дизлайк и лайк не-яндекса — `sc::is_liked`/`set_like_async` (`vk::set_like`/`yt::set_like`/`sc::set_like`).
  Открытие/закрытие поиска сбрасывает результаты и инкрементит `search_gen`.
  Правила Slint 1.18, на которые уже наступали: глобалу нельзя присвоить свойство из AppWindow (`T.top: root.top` — Parse error);
  `fit: cover` → `image-fit: ImageFit.cover`; `vertical-alignment: bottom` → `TextVerticalAlignment.bottom`;
  у `edited`/`accepted` у TextInput нет аргументов (`accepted => { ... root.text; }`); `visible:` нельзя на детях layout'ов
  (использовать `if cond : Elem {}`), но `y:` внутри HorizontalLayout работает; компоненты объявляются до использования.
  Тактильность: `Btn`/`Chip`/`NavTab`/`CardTile` — `opacity: ta.pressed ? … : 1` + `animate opacity 80ms`, `Btn` отдаёт `out property <bool> pressed`;
  `PillButton` — `ta-b.pressed` → фон `#ffffff26`; ActionRow/TrackLine — смена фона при нажатии. `Flickable interactive: false` пробрасывает
  события в TouchArea под ним; `TouchArea` шлёт `pointer-event` Up уже после сброса `pressed`, а при быстрых `input swipe` (<300мс) свайп может
  не набрать `dx` — проверять свайпы 500мс. В Slint 1.18 `horizontal-stretch` работает только при `alignment: stretch` у лейаута.
- YouTube Music на Android: `yt::info` — InnerTube `player` клиентом `ANDROID_VR` (itag 140, прямые URL без расшифровки подписи);
  `yt-dlp`/ffmpeg/браузер на Android не используются (десктоп по-прежнему через `yt-dlp`).
- Десктопные тесты: `cargo test --release --lib` (на NUC) — 148 passed, 15 ignored.
- Десктопный `music-rust` при этом по-прежнему собирается из `Cargo.toml` в корне (`--bin music-rust`).

## Чего не трогать

- Обход DataDome/captcha SoundCloud — не нужен (лайки SoundCloud через API блокируются 403, это известно).
- Прокси YouTube Music — HTTP/HTTPS; `socks://` не поддерживается (в reqwest нет фичи `socks`), в UI так и написано.
- Не пушить и не публиковать релизы без запроса пользователя (кроме явной просьбы обновить GitHub-страницу/релиз).

## Проверка

- Всё видимое глазами (UI, установщик) проверять скриншотами: `cd C:\Users\zxcPap14\opencode-shots; node shot.js snapwin --title "Яндекс Музыка Rust"`; окна Inno Setup — через `PrintWindow` по `MainWindowHandle`.
- Лог приложения: `%APPDATA%\music-rust\log.txt`; конфиг: `%APPDATA%\music-rust\config.json`.
- Документация: `README.md` (страница GitHub), `packaging/windows/README.md`, `assets/tools/README.md` (→ `TOOLS.txt`), `SOUNDCLOUD.md`, `docs/android/ARCHITECTURE.md`, `docs/android/mobile-v2.md`.
