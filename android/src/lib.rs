//! Точка входа Android: NativeActivity грузит `libmusic_rust_android.so` и зовёт `android_main`.
//! Всё остальное (окно Slint, ядро сервисов и плеера) живёт в крейте `music-rust`.

#[no_mangle]
pub extern "C" fn android_main(app: slint::android::AndroidApp) {
    music_rust::android_main_entry(app);
}
