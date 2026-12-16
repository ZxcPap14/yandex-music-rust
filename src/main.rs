//! Яндекс Музыка Rust — неофициальный клиент Яндекс Музыки. Точка входа: один экземпляр
//! на пользователя, выбор рендерера, запуск окна.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod anticensor;
mod api;
mod assets;
mod auth;
mod client;
mod config;
mod discord;
mod eq;
mod crossfade;
mod audio_decoder;
mod flac;
mod gui;
mod history;
mod http_tls;
mod i18n;
mod images;
mod landing;
#[cfg(any(windows, target_os = "macos"))]
mod media;
#[cfg(target_os = "linux")]
mod mpris;
mod net;
mod palette;
mod player;
mod playback_rules;
mod sc;
#[cfg(not(target_os = "macos"))]
mod secret;
#[cfg(target_os = "macos")]
mod session_file;
#[cfg(any(windows, target_os = "macos"))]
mod spectrum;
mod stream;
#[cfg_attr(windows, path = "sys/windows.rs")]
#[cfg_attr(target_os = "linux", path = "sys/linux.rs")]
#[cfg_attr(target_os = "macos", path = "sys/macos.rs")]
mod sys;
mod tags;
mod tools;
#[cfg(windows)]
mod tray;
mod update;
mod yandex_id;
mod yt;
mod yt_login;
mod yt_stream;

fn main() -> Result<(), slint::PlatformError> {
    #[cfg(target_os = "linux")]
    sys::audio_identity();
    // После обновления старая версия ещё закрывается: ждём её до 15 секунд.
    let after_update = std::env::args().any(|a| a == update::AFTER_UPDATE);
    let mut claimed = sys::claim_instance();
    for _ in 0..60 {
        if claimed || !after_update {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        claimed = sys::claim_instance();
    }
    if !claimed {
        // Второй запуск просто показывает уже открытое окно.
        sys::wake_existing();
        return Ok(());
    }
    let cfg = config::Config::load_settings();
    let backend = slint::BackendSelector::new().backend_name("winit".into());
    #[cfg(target_os = "linux")]
    let backend = backend.renderer_name("skia-software".into());
    #[cfg(windows)]
    let backend = windows_backend(backend, std::env::args_os().any(|arg| arg == "--software-rendering"));
    #[cfg(target_os = "macos")]
    let backend = {
        use slint::winit_030::winit::platform::macos::WindowAttributesExtMacOS;

        let mut settings = slint::wgpu_30::WGPUSettings::default();
        settings.backends = wgpu::Backends::METAL;
        settings.device_memory_hints = wgpu::MemoryHints::MemoryUsage;
        backend.renderer_name("skia".into()).require_wgpu_30(slint::wgpu_30::WGPUConfiguration::Automatic(settings))
            .with_winit_window_attributes_hook(|window| {
                window.with_title_hidden(true).with_titlebar_transparent(true).with_fullsize_content_view(true)
            })
    };
    #[cfg(windows)]
    match backend.select() {
        Err(error) if error.to_string().contains("no GPU-backed WGPU adapter") => {
            config::log(format!("Аппаратный DirectX 12 недоступен: {error}"));
            slint::BackendSelector::new().backend_name("winit".into())
                .renderer_name("skia-software".into()).select()?;
        }
        result => result?,
    }
    #[cfg(not(windows))]
    backend.select()?;
    // По app_id (Wayland) и WM_CLASS (X11) окружение находит .desktop и значок.
    #[cfg(target_os = "linux")]
    slint::set_xdg_app_id(env!("CARGO_PKG_NAME"))?;
    update::cleanup();
    sys::refresh_autostart();
    // Без трея на Linux спрятанное окно было бы не вернуть.
    let start_hidden = cfg!(windows) && std::env::args().any(|a| a == "--tray");
    gui::run(start_hidden, cfg)
}

#[cfg(windows)]
fn windows_backend(backend: slint::BackendSelector, software: bool) -> slint::BackendSelector {
    if software {
        return backend.renderer_name("skia-software".into());
    }
    let mut settings = slint::wgpu_30::WGPUSettings::default();
    settings.backends = wgpu::Backends::DX12;
    settings.device_memory_hints = wgpu::MemoryHints::MemoryUsage;
    backend.renderer_name("skia".into())
        .require_wgpu_30(slint::wgpu_30::WGPUConfiguration::Automatic(settings))
}
