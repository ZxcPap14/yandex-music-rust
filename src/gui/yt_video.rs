//! Видео-режим YouTube Music: локальный сервер (`yt_stream`) отдаёт прогрессивную
//! https-дорожку googlevideo кусками по 512 КБ, ffmpeg декодирует её в кадры RGBA
//! (360p/480p/720p/1080p), они показываются на весь экран в полноэкранном плеере.

use super::*;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicU64;
use std::sync::{Mutex, OnceLock};

struct Quality {
    label: &'static str,
    /// Максимальная высота видео-дорожки, которую просим у yt-dlp.
    height: u64,
    w: u32,
    h: u32,
}

const QUALITIES: [Quality; 4] = [
    Quality { label: "360", height: 360, w: 640, h: 360 },
    Quality { label: "480", height: 480, w: 854, h: 480 },
    Quality { label: "720", height: 720, w: 1280, h: 720 },
    Quality { label: "1080", height: 1080, w: 1920, h: 1080 },
];
const FPS: f64 = 30.0;

fn quality(label: &str) -> &'static Quality {
    QUALITIES.iter().find(|q| q.label == label).unwrap_or(&QUALITIES[3])
}

struct Active {
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    frames: Arc<AtomicU64>,
    start_pos: f32,
    track_id: String,
    quality: String,
    /// Локальный HTTP-сервер с кусками видео; живёт, пока активен клип.
    _server: crate::yt_stream::VideoServer,
}

fn kill(a: &Active) {
    a.stop.store(true, Ordering::Relaxed);
    if let Some(mut ch) = a.child.lock().unwrap().take() {
        let _ = ch.kill();
        let _ = ch.wait();
    }
}

fn spawn_clip(player: Player, video_id: String, track_id: String, start_pos: f32, q: &'static Quality) -> Result<Active, String> {
    let (url, size) = crate::yt::video_url(&video_id, q.height)?;
    // ffmpeg получает видео с локального сервера: он режет длинные ответы googlevideo на куски
    // Range-запросами с повторами (прямое соединение обрывается на ~4 МБ).
    let server = crate::yt_stream::serve(&url, size)?;
    let url = server.url();
    let (fw, fh) = (q.w as usize, q.h as usize);
    let frame_bytes = fw * fh * 4;
    let stop = Arc::new(AtomicBool::new(false));
    let frames = Arc::new(AtomicU64::new(0));
    let vf = format!(
        "fps={FPS},scale={fw}:{fh}:force_original_aspect_ratio=increase,crop={fw}:{fh}"
    );
    let args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-ss".into(),
        format!("{:.2}", start_pos.max(0.0)),
        "-i".into(),
        url,
        "-an".into(),
        "-vf".into(),
        vf,
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "rgba".into(),
        "pipe:1".into(),
    ];
    let mut cmd = Command::new(crate::yt::ffmpeg());
    cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd.spawn().map_err(|e| format!("YouTube видео: ffmpeg не запустился ({e})"))?;
    let mut stdout = child.stdout.take().ok_or_else(|| "YouTube видео: нет pipe у ffmpeg".to_string())?;
    let child_slot = Arc::new(Mutex::new(Some(child)));
    let stop2 = stop.clone();
    let frames2 = frames.clone();
    let ch2 = child_slot.clone();
    let pl = player;
    let _ = std::thread::Builder::new().name("yt-video".into()).spawn(move || {
        let mut buf = vec![0u8; frame_bytes];
        // Один кадр в полёте до отрисовки: если UI не успевает, кадры пропускаем, а не копим.
        let in_flight = Arc::new(AtomicBool::new(false));
        loop {
            if stop2.load(Ordering::Relaxed) {
                break;
            }
            let st = pl.state();
            if !st.playing {
                std::thread::sleep(Duration::from_millis(30));
                continue;
            }
            let n = frames2.load(Ordering::Relaxed);
            let desired = start_pos as f64 + n as f64 / FPS;
            let pos = st.position as f64;
            if pos + 0.30 < desired {
                std::thread::sleep(Duration::from_millis(15));
                continue;
            }
            if stdout.read_exact(&mut buf).is_err() {
                break;
            }
            frames2.fetch_add(1, Ordering::Relaxed);
            let pos2 = pl.state().position as f64;
            let desired2 = start_pos as f64 + (n + 1) as f64 / FPS;
            if pos2 > desired2 + 0.6 {
                continue;
            }
            if in_flight.swap(true, Ordering::Relaxed) {
                continue;
            }
            let frame = Arc::new(buf.clone());
            let flight = in_flight.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let img = Image::from_rgba8(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    frame.as_slice(),
                    fw as u32,
                    fh as u32,
                ));
                with_ctx(|c| c.ui().global::<App>().set_yt_frame(img));
                flight.store(false, Ordering::Relaxed);
            });
        }
        if let Some(mut ch) = ch2.lock().unwrap().take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
    });
    Ok(Active { stop, child: child_slot, frames, start_pos, track_id, quality: q.label.to_string(), _server: server })
}

fn watch(player: Player) {
    let mut cur: Option<Active> = None;
    let mut frame_sent = false;
    let mut fail_until: Option<Instant> = None;
    let mut last_frames = 0u64;
    let mut last_change = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let (tx, rx) = std::sync::mpsc::channel::<(bool, i32, bool)>();
        let _ = slint::invoke_from_event_loop(move || {
            with_ctx(|c| {
                let ui = c.ui();
                let app = ui.global::<App>();
                let _ = tx.send((app.get_fullscreen(), app.get_service(), app.get_yt_video()));
            });
        });
        let (fullscreen, service, want_video) = rx.recv_timeout(Duration::from_millis(600)).unwrap_or((false, 0, false));
        let st = player.state();
        let track = st.track.clone();
        let active = fullscreen
            && service == 2
            && want_video
            && track.as_ref().is_some_and(|t| t.id.starts_with("yt:"));
        if !active {
            if let Some(a) = cur.take() {
                kill(&a);
            }
            if frame_sent {
                frame_sent = false;
                let _ = slint::invoke_from_event_loop(|| {
                    with_ctx(|c| c.ui().global::<App>().set_yt_frame(Image::default()));
                });
            }
            continue;
        }
        let Some(t) = track else { continue };
        let pos = st.position.max(0.0);
        let frames_now = cur.as_ref().map(|a| a.frames.load(Ordering::Relaxed)).unwrap_or(0);
        if frames_now != last_frames {
            last_frames = frames_now;
            last_change = Instant::now();
        }
        let stalled = last_change.elapsed() > Duration::from_millis(2500);
        let qlabel = crate::sc::yt_quality();
        let q = quality(&qlabel);
        let need_new = match &cur {
            None => true,
            Some(a) if a.track_id != t.id || a.quality != q.label => true,
            Some(a) => {
                // Ожидаемая позиция по числу отданных кадров. Видео может отставать на пару
                // секунд (медленный поток) — тогда просто пропускает кадры; перезапуск только
                // при перемотке назад, очень большом отставании или если кадры замерли.
                let expected = a.start_pos + frames_now as f32 / FPS as f32;
                let lag = pos - expected;
                st.playing && (lag < -6.0 || lag > 12.0 || (lag > 4.0 && stalled))
            }
        };
        if need_new && fail_until.is_none_or(|at| Instant::now() >= at) {
            if let Some(a) = cur.take() {
                kill(&a);
            }
            let vid = t.id.trim_start_matches("yt:").to_string();
            match spawn_clip(player.clone(), vid, t.id.clone(), pos, q) {
                Ok(a) => {
                    crate::config::log(format!("YouTube: видео-режим — {} с {:.1} с, {}p", t.id, pos, q.label));
                    cur = Some(a);
                    frame_sent = true;
                }
                Err(e) => {
                    crate::config::log(format!("YouTube: {e}"));
                    fail_until = Some(Instant::now() + Duration::from_secs(3));
                }
            }
        }
    }
}

pub(super) fn register(app: &App) {
    app.set_yt_quality(crate::sc::yt_quality().into());
    app.on_yt_quality_cycle(|| {
        with_ctx(|c| {
            let ui = c.ui();
            let app = ui.global::<App>();
            let cur = app.get_yt_quality().to_string();
            let next = match cur.as_str() {
                "360" => "480",
                "480" => "720",
                "720" => "1080",
                _ => "360",
            };
            app.set_yt_quality(next.into());
            crate::sc::set_yt_quality(next);
            c.toast(format!("Качество видео: {next}p").as_str());
            crate::config::log(format!("YouTube: качество видео {next}p"));
        });
    });
    app.on_yt_video_toggle(|| {
        with_ctx(|c| {
            let ui = c.ui();
            let app = ui.global::<App>();
            let on = !app.get_yt_video();
            app.set_yt_video(on);
            if !on {
                app.set_yt_frame(Image::default());
            }
            if app.get_service() == 2 {
                c.toast(if on { "Видео-режим включён" } else { "Аудио-режим (видео выключено)" });
            }
            crate::config::log(format!("YouTube: видео-режим {}", if on { "вкл" } else { "выкл" }));
        });
    });
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let Some(player) = CTX.with(|c| c.borrow().clone()).map(|c| c.player.clone()) else { return };
    let _ = std::thread::Builder::new().name("yt-video-watch".into()).spawn(move || watch(player));
}
