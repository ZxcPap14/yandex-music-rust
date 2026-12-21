# Windows 10 и 11 x64

Откройте `music-rust.exe`. При установленном Microsoft Visual C++ Redistributable x64 достаточно одного EXE. В переносимой сборке нужные библиотеки уже лежат рядом с ним.

Для сборки нужны Rust stable (MSVC, не ниже 1.92), Visual Studio Build Tools с компонентом **Desktop development with C++** и Windows SDK. Запустите в корне проекта:

```powershell
cargo build --release --locked --target x86_64-pc-windows-msvc
cargo test --release --locked --target x86_64-pc-windows-msvc
```

Готовый файл находится в `target\x86_64-pc-windows-msvc\release\music-rust.exe`. Можно указать путь к компилятору ресурсов в переменной `RC`.

Установщик собирается скриптом `packaging\windows\build-installer.ps1` (нужен Inno Setup 6.3+ или 7; путь к `ISCC.exe` можно передать параметром `-Iscc`):

```powershell
cargo build --release --locked --target x86_64-pc-windows-msvc
powershell -ExecutionPolicy Bypass -File packaging\windows\build-installer.ps1 -Exe target\x86_64-pc-windows-msvc\release\music-rust.exe
```

Результат — `target\installer\music-rust-windows-x64-setup.exe`. Установка идёт в `%LOCALAPPDATA%\Programs\music-rust` без прав администратора, кладёт рядом с exe библиотеки VC++ Runtime, создаёт ярлык в меню «Пуск» (и по желанию на рабочем столе) и деинсталлятор; настройки и кэш в `%APPDATA%\music-rust` и `%LOCALAPPDATA%\music-rust` не трогаются. Встроенное автообновление заменяет exe в этой же папке, так что установка обновляется без переустановки.

На странице компонентов установщика можно снять галочки с «Яндекс Музыка», «SoundCloud», «YouTube Music» или «ВКонтакте» — должен остаться хотя бы один сервис. Выбор записывается в `services.txt` рядом с exe и применяется при первом запуске новой установки; дальше сервисы включаются и выключаются в настройках самого приложения (раздел «Сервисы»). Компонент «YouTube Music» дополнительно кладёт `yt-dlp.exe` и `ffmpeg.exe` в `{app}\tools`; без него утилиты можно доустановить из приложения (Настройки YouTube Music → «Установить с GitHub», файлы `yt-dlp.exe.zlib` и `ffmpeg.exe.zlib` из последнего релиза GitHub сохраняются в `%LOCALAPPDATA%\music-rust\tools`). При обновлении установщиком старая папка `{app}\tools` удаляется и пересоздаётся только при выбранном компоненте YouTube Music. Подключение YouTube Music (авто, напрямую или свой HTTP-прокси) настраивается в меню профиля YouTube Music → «Настройки YouTube Music». Компонент «ВКонтакте» пишет `vk=1` в `services.txt`; вход выполняется в самом приложении (страница «Войти во ВКонтакте» — QR-код VK ID, при защите входа код из приложения; сессия хранится в `%APPDATA%\music-rust\vk.json`).

На Windows быстрые действия открываются по **Ctrl+K**. При проблемах с драйвером можно запустить `music-rust.exe --software-rendering`.

Фон «Моей волны» использует DirectX 12 и синхронизацию с частотой дисплея. Если аппаратный DirectX 12 недоступен или выбран `--software-rendering`, используется программная отрисовка со статичным фоном.
