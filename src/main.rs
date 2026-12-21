//! Яндекс Музыка Rust — неофициальный клиент Яндекс Музыки. Точка входа десктопа.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> Result<(), slint::PlatformError> {
    music_rust::run_desktop()
}
