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

fn wait_until(t: Instant) {
    loop {
        let now = Instant::now();
        if now >= t {
            break;
        }
        let left = t - now;
        // У Sleep шаг ~15.6 мс: далёкий остаток спим, последние миллисекунды докручиваем.
        if left > Duration::from_millis(17) {
            std::thread::sleep(left - Duration::from_millis(15));
        } else {
            std::thread::yield_now();
        }
    }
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
    // Окно 1280x800: кадр крупнее 1280x720 всё равно не видно, а 8 МБ RGBA на кадр
    // (1920x1080) тормозят отрисовку.
    let (fw, fh) = ((q.w as usize).min(1280), (q.h as usize).min(720));
    let frame_bytes = fw * fh * 4;
    let stop = Arc::new(AtomicBool::new(false));
    let frames = Arc::new(AtomicU64::new(0));
    let vf = format!(
        "fps={FPS},scale={fw}:{fh}:force_original_aspect_ratio=increase,crop={fw}:{fh}"
    );
    let args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-ss".into(),
        format!("{:.2}", start_pos.max(0.0)),
        "-i".into(),
        url.clone(),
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
    cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|e| format!("YouTube видео: ffmpeg не запустился ({e})"))?;
    let mut stdout = child.stdout.take().ok_or_else(|| "YouTube видео: нет pipe у ffmpeg".to_string())?;
    let mut stderr = child.stderr.take();
    let _ = crate::config::log(format!(
        "YouTube видео: ffmpeg старт {track_id} {label}p с {:.1} с, размер {size} байт, {url}",
        start_pos.max(0.0),
        label = q.label
    ));
    if let Some(err) = stderr.take() {
        let tid = track_id.clone();
        let _ = std::thread::Builder::new().name("yt-ffmpeg-err".into()).spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(err).lines().map_while(Result::ok) {
                let line = line.trim().to_string();
                if !line.is_empty() {
                    let _ = crate::config::log(format!("YouTube ffmpeg [{tid}]: {}", line.chars().take(300).collect::<String>()));
                }
            }
        });
    }
    let child_slot = Arc::new(Mutex::new(Some(child)));
    let stop2 = stop.clone();
    let frames2 = frames.clone();
    let ch2 = child_slot.clone();
    let pl = player;
    let tid = track_id.clone();
    let qlabel = q.label.to_string();
    let _ = std::thread::Builder::new().name("yt-video".into()).spawn(move || {
        let mut buf = vec![0u8; frame_bytes];
        // Один кадр в полёте до отрисовки: если UI не успевает, кадры пропускаем, а не копим.
        let in_flight = Arc::new(AtomicBool::new(false));
        let ui_ms = Arc::new(AtomicU64::new(0));
        let mut read_n = 0u64;
        let mut sent = 0u64;
        let mut skip_flight = 0u64;
        let mut skip_late = 0u64;
        let mut read_spent = Duration::ZERO;
        let mut first_frame: Option<Duration> = None;
        let mut last_stat = Instant::now();
        let mut last_stat_read = 0u64;
        let mut last_stat_sent = 0u64;
        let mut exit_reason = "стоп";
        // Позиция плеера обновляется раз в 200 мс, поэтому расписание кадров ведём по
        // стенным часам от опорной точки, а позицию используем только для коррекции.
        let mut anchor: Option<(Instant, f64)> = None;
        loop {
            if stop2.load(Ordering::Relaxed) {
                break;
            }
            let st = pl.state();
            let now = Instant::now();
            if !st.playing {
                anchor = None;
                std::thread::sleep(Duration::from_millis(30));
                continue;
            }
            let (at, pos0) = *anchor.get_or_insert((now, st.position as f64));
            let mut wall = pos0 + now.duration_since(at).as_secs_f64();
            if (st.position as f64 - wall).abs() > 0.4 {
                anchor = Some((now, st.position as f64));
                wall = st.position as f64;
            }
            let (at, pos0) = anchor.unwrap();
            let n = frames2.load(Ordering::Relaxed);
            let due = start_pos as f64 + n as f64 / FPS;
            // Читаем кадр с небольшим запасом, чтобы отдать его ровно к сроку.
            if wall + 0.014 < due {
                let target = at + Duration::from_secs_f64((due - 0.014 - pos0).max(0.0));
                wait_until(target);
                continue;
            }
            let rt = Instant::now();
            if let Err(e) = stdout.read_exact(&mut buf) {
                exit_reason = if e.kind() == std::io::ErrorKind::UnexpectedEof { "ffmpeg закрыл поток (EOF)" } else { "ошибка чтения кадра" };
                let _ = crate::config::log(format!("YouTube video [{tid}]: чтение кадра прервано ({e})"));
                break;
            }
            read_spent += rt.elapsed();
            read_n += 1;
            if first_frame.is_none() {
                first_frame = Some(started.elapsed());
                let _ = crate::config::log(format!(
                    "YouTube video [{tid}]: первый кадр через {} мс, {qlabel}p, {}x{}",
                    started.elapsed().as_millis(),
                    fw,
                    fh
                ));
            }
            frames2.fetch_add(1, Ordering::Relaxed);
            let wall2 = pos0 + Instant::now().duration_since(at).as_secs_f64();
            let due2 = start_pos as f64 + (n + 1) as f64 / FPS;
            if wall2 > due2 + 0.6 {
                skip_late += 1;
                continue;
            }
            // Ждём освобождения UI (кадр рисуется 5–10 мс), изредка пропускаем.
            let mut waited = 0u32;
            while in_flight.load(Ordering::Relaxed) && waited < 80 {
                std::thread::sleep(Duration::from_millis(2));
                waited += 2;
            }
            if in_flight.swap(true, Ordering::Relaxed) {
                skip_flight += 1;
                continue;
            }
            sent += 1;
            let frame = Arc::new(buf.clone());
            let flight = in_flight.clone();
            let ui_ms2 = ui_ms.clone();
            let t0 = Instant::now();
            let _ = slint::invoke_from_event_loop(move || {
                let img = Image::from_rgba8(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    frame.as_slice(),
                    fw as u32,
                    fh as u32,
                ));
                with_ctx(|c| c.ui().global::<App>().set_yt_frame(img));
                ui_ms2.store(t0.elapsed().as_millis() as u64, Ordering::Relaxed);
                flight.store(false, Ordering::Relaxed);
            });
            if last_stat.elapsed() >= Duration::from_secs(2) {
                let dt = last_stat.elapsed().as_secs_f64();
                let r = read_n - last_stat_read;
                let sn = sent - last_stat_sent;
                let avg_read = if read_n > 0 { read_spent.as_secs_f64() * 1000.0 / read_n as f64 } else { 0.0 };
                let _ = crate::config::log(format!(
                    "YouTube video [{tid}] stats: +{:.1}s прочитано {} ({:.1}/с), отправлено {} ({:.1}/с), пропущено UI-занят {}, поздно {}, чтение {:.0} мс/кадр, UI-кадр {} мс, pos={:.1}",
                    dt,
                    r,
                    r as f64 / dt,
                    sn,
                    sn as f64 / dt,
                    skip_flight,
                    skip_late,
                    avg_read,
                    ui_ms.load(Ordering::Relaxed),
                    pl.state().position
                ));
                last_stat = Instant::now();
                last_stat_read = read_n;
                last_stat_sent = sent;
            }
        }
        if stop2.load(Ordering::Relaxed) {
            exit_reason = "остановлен";
        }
        let mut status_txt = String::from("нет процесса");
        if let Some(mut ch) = ch2.lock().unwrap().take() {
            let _ = ch.kill();
            if let Ok(status) = ch.wait() {
                status_txt = format!("{status:?}");
            }
        }
        let _ = crate::config::log(format!(
            "YouTube video [{tid}]: поток кадров завершён ({exit_reason}); прочитано {read_n}, отправлено {sent}, пропущено UI-занят {skip_flight}, поздно {skip_late}; ffmpeg {status_txt}"
        ));
    });
    Ok(Active { stop, child: child_slot, frames, start_pos, track_id, quality: q.label.to_string(), _server: server })
}

fn watch(player: Player) {
    let mut cur: Option<Active> = None;
    let mut frame_sent = false;
    let mut fail_until: Option<Instant> = None;
    let mut last_frames = 0u64;
    let mut last_change = Instant::now();
    let mut last_watch_log = Instant::now();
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
        let (fullscreen, service, want_video) = match rx.recv_timeout(Duration::from_millis(1500)) {
            Ok(v) => v,
            Err(e) => {
                if cur.is_some() {
                    let _ = crate::config::log(format!("YouTube watch: опрос UI не ответил ({e})"));
                }
                // Сбой опроса не повод убивать клип: решат сторож и реальные флаги.
                continue;
            }
        };
        let st = player.state();
        let track = st.track.clone();
        let active = fullscreen
            && service == 2
            && want_video
            && track.as_ref().is_some_and(|t| t.id.starts_with("yt:"));
        if !active {
            if let Some(a) = cur.take() {
                let _ = crate::config::log(format!(
                    "YouTube watch: клип остановлен (fullscreen={fullscreen}, service={service}, want_video={want_video}, track={:?})",
                    track.as_ref().map(|t| t.id.clone())
                ));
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
        let (need_new, reason) = match &cur {
            None => (true, "старт".to_string()),
            Some(a) if a.track_id != t.id => (true, "смена трека".to_string()),
            Some(a) if a.quality != q.label => (true, "смена качества".to_string()),
            Some(a) => {
                // Ожидаемая позиция по числу отданных кадров. Видео может отставать на пару
                // секунд (медленный поток) — тогда просто пропускает кадры; перезапуск только
                // при перемотке назад, очень большом отставании или если кадры замерли.
                let expected = a.start_pos + frames_now as f32 / FPS as f32;
                let lag = pos - expected;
                let restart = st.playing && (lag < -1.5 || lag > 14.0 || (lag > 8.0 && stalled));
                (restart, format!("перезапуск: lag={lag:.1}, кадров={frames_now}, stalled={stalled}, playing={}", st.playing))
            }
        };
        if let Some(a) = &cur {
            if last_watch_log.elapsed() >= Duration::from_secs(2) {
                let expected = a.start_pos + frames_now as f32 / FPS as f32;
                let _ = crate::config::log(format!(
                    "YouTube watch: {} pos={:.1} expected={:.1} lag={:.2} frames={} stalled={} playing={}",
                    t.id,
                    pos,
                    expected,
                    pos - expected,
                    frames_now,
                    stalled,
                    st.playing
                ));
                last_watch_log = Instant::now();
            }
        }
        if need_new && fail_until.is_none_or(|at| Instant::now() >= at) {
            if let Some(a) = cur.take() {
                kill(&a);
            }
            let vid = t.id.trim_start_matches("yt:").to_string();
            match spawn_clip(player.clone(), vid, t.id.clone(), pos, q) {
                Ok(a) => {
                    crate::config::log(format!("YouTube: видео-режим — {} с {:.1} с, {}p ({reason})", t.id, pos, q.label));
                    cur = Some(a);
                    frame_sent = true;
                    last_watch_log = Instant::now();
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
