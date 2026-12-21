//! Платформенный слой Android: пути, буфер обмена, открытие ссылок, модель устройства.
//! Всё, что нужно ядру, работает через JNI с Activity из `slint::android::AndroidApp`.

use jni::objects::{JObject, JString, JValue};
use jni::JavaVM;
use std::path::PathBuf;
use std::sync::OnceLock;

static APP: OnceLock<slint::android::AndroidApp> = OnceLock::new();

pub(crate) fn init(app: &slint::android::AndroidApp) {
    let _ = APP.set(app.clone());
}

pub(crate) fn with_env<T>(f: impl FnOnce(&mut jni::JNIEnv, &JObject) -> jni::errors::Result<T>) -> Option<T> {
    let app = APP.get()?;
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }.ok()?;
    let mut env = vm.attach_current_thread_permanently().ok()?;
    let activity = unsafe { JObject::from_raw(app.activity_as_ptr().cast()) };
    let result = f(&mut env, &activity);
    if result.is_err() {
        let _ = env.exception_clear();
    }
    result.ok()
}

fn java_string(env: &mut jni::JNIEnv, obj: &JObject) -> Option<String> {
    if obj.is_null() {
        return None;
    }
    let js = unsafe { JString::from_raw(obj.as_raw()) };
    env.get_string(&js).ok().map(Into::into)
}

fn files_dir() -> Option<PathBuf> {
    APP.get()?.internal_data_path()
}

pub(crate) fn config_base() -> PathBuf {
    files_dir().unwrap_or_else(|| PathBuf::from("/data/data/ru.zxcpap14.musicrust/files"))
}

pub(crate) fn cache_base() -> PathBuf {
    if let Some(app) = APP.get() {
        // android-activity не отдаёт cache_path напрямую: он рядом с files.
        if let Some(files) = app.internal_data_path() {
            if let Some(parent) = files.parent() {
                return parent.join("cache");
            }
        }
    }
    PathBuf::from("/data/data/ru.zxcpap14.musicrust/cache")
}

pub(crate) fn music_dir() -> PathBuf {
    APP.get()
        .and_then(|a| a.external_data_path())
        .map(|p| p.join("Music"))
        .unwrap_or_else(|| config_base().join("Music"))
}

pub(crate) fn hostname() -> Option<String> {
    with_env(|env, _| {
        let value = env.get_static_field("android/os/Build", "MODEL", "Ljava/lang/String;")?;
        let obj = value.l()?;
        Ok(java_string(env, &obj))
    })
    .flatten()
    .filter(|s| !s.trim().is_empty())
}

pub(crate) fn open_url(url: &str) {
    let _ = with_env(|env, activity| {
        let url_s = env.new_string(url)?;
        let uri = env
            .call_static_method(
                "android/net/Uri",
                "parse",
                "(Ljava/lang/String;)Landroid/net/Uri;",
                &[JValue::Object(&url_s)],
            )?
            .l()?;
        let action = env.new_string("android.intent.action.VIEW")?;
        let intent = env.new_object(
            "android/content/Intent",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&action)],
        )?;
        let intent = env.call_method(
            &intent,
            "setData",
            "(Landroid/net/Uri;)Landroid/content/Intent;",
            &[JValue::Object(&uri)],
        )?;
        let intent = intent.l()?;
        // FLAG_ACTIVITY_NEW_TASK = 0x10000000
        env.call_method(&intent, "addFlags", "(I)Landroid/content/Intent;", &[JValue::Int(0x1000_0000)])?;
        env.call_method(activity, "startActivity", "(Landroid/content/Intent;)V", &[JValue::Object(&intent)])?;
        Ok(())
    });
}

/// Запустить системный установщик для APK, скачанного в `cache/updates` (файл отдаёт `ApkProvider`).
pub(crate) fn install_apk(path: &str) -> bool {
    with_env(|env, activity| {
        let path_s = env.new_string(path)?;
        let v = env.call_static_method(
            "ru/zxcpap14/musicrust/Updater",
            "installApk",
            "(Landroid/content/Context;Ljava/lang/String;)Z",
            &[JValue::Object(activity), JValue::Object(&path_s)],
        )?;
        Ok(v.z()?)
    })
    .unwrap_or(false)
}

// Мобильный UI зовёт `crate::sys::android::install_apk`; на Android `sys` и есть этот файл.
pub(crate) mod android {
    pub(crate) use super::install_apk;
}

pub(crate) fn copy_text(text: &str) {
    let _ = with_env(|env, activity| {
        let label = env.new_string("music-rust")?;
        let content = env.new_string(text)?;
        let clip = env
            .call_static_method(
                "android/content/ClipData",
                "newPlainText",
                "(Ljava/lang/CharSequence;Ljava/lang/CharSequence;)Landroid/content/ClipData;",
                &[JValue::Object(&label), JValue::Object(&content)],
            )?
            .l()?;
        let name = env.new_string("clipboard")?;
        let manager = env
            .call_method(
                activity,
                "getSystemService",
                "(Ljava/lang/String;)Ljava/lang/Object;",
                &[JValue::Object(&name)],
            )?
            .l()?;
        env.call_method(
            &manager,
            "setPrimaryClip",
            "(Landroid/content/ClipData;)V",
            &[JValue::Object(&clip)],
        )?;
        Ok(())
    });
}

pub(crate) fn system_light_theme() -> bool {
    false
}

/// Текст из буфера обмена Android (только когда приложение на переднем плане).
pub(crate) fn read_clipboard() -> String {
    with_env(|env, activity| {
        let name = env.new_string("clipboard")?;
        let manager = env
            .call_method(
                activity,
                "getSystemService",
                "(Ljava/lang/String;)Ljava/lang/Object;",
                &[JValue::Object(&name)],
            )?
            .l()?;
        let clip = env
            .call_method(&manager, "getPrimaryClip", "()Landroid/content/ClipData;", &[])?
            .l()?;
        if clip.is_null() {
            return Ok(String::new());
        }
        let count = env.call_method(&clip, "getItemCount", "()I", &[])?.i()?;
        if count <= 0 {
            return Ok(String::new());
        }
        let item = env.call_method(&clip, "getItemAt", "(I)Landroid/content/ClipData$Item;", &[JValue::Int(0)])?.l()?;
        let text = env
            .call_method(&item, "coerceToText", "(Landroid/content/Context;)Ljava/lang/CharSequence;", &[JValue::Object(activity)])?
            .l()?;
        if text.is_null() {
            return Ok(String::new());
        }
        let s = env
            .call_method(&text, "toString", "()Ljava/lang/String;", &[])?
            .l()?;
        Ok(java_string(env, &s).unwrap_or_default())
    })
    .unwrap_or_default()
}

pub(crate) fn animations_enabled() -> bool {
    true
}

pub(crate) fn trim_memory() {}

pub(crate) fn release_memory() {}

/// Высота системной строки состояния в логических пикселях (для верхнего отступа UI).
pub(crate) fn status_bar_height() -> f32 {
    with_env(|env, activity| {
        let resources = env.call_method(activity, "getResources", "()Landroid/content/res/Resources;", &[])?.l()?;
        let name = env.new_string("status_bar_height")?;
        let kind = env.new_string("dimen")?;
        let pkg = env.new_string("android")?;
        let id = env
            .call_method(
                &resources,
                "getIdentifier",
                "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I",
                &[JValue::Object(&name), JValue::Object(&kind), JValue::Object(&pkg)],
            )?
            .i()?;
        let px = if id != 0 {
            env.call_method(&resources, "getDimensionPixelSize", "(I)I", &[JValue::Int(id)])?.i()? as f32
        } else {
            72.0
        };
        let metrics = env
            .call_method(&resources, "getDisplayMetrics", "()Landroid/util/DisplayMetrics;", &[])?
            .l()?;
        let density = env.get_field(&metrics, "density", "F")?.f()?;
        Ok(if density > 0.0 { px / density } else { 24.0 })
    })
    .unwrap_or(24.0)
}
