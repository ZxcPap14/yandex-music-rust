//! Окно на Slint: связывает интерфейс с плеером и данными.

slint::include_modules!();

mod history_ui;
mod landing_ui;
mod sc_ui;
mod yt_video;
mod multivibe;
mod quick_actions;
mod track_rows;
use track_rows::TrackRows;
#[cfg(test)]
mod playback_tests;
#[cfg(any(windows, target_os = "macos"))]
mod wave_visual;

use crate::api::{album_kind_word, personal_wave_seeds, Account, AccountError, Album, Api, Card, Collection, Pin, Playlist, Track, WaveFilters, WheelAction};
use crate::assets::Sprite;
use crate::config::{log, Config, LoginStorage};
use crate::images::Images;
use crate::net::{tracks_word, Data, ListData, Net};
use crate::player::{After, Cmd, ListKind, Player, Repeat, Source, Status};
use crate::sys;
use slint::winit_030::{winit, WinitWindowAccessor};
use slint::{Color, ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn show_playback_rules(app: &App<'_>, rules: &crate::playback_rules::PlaybackRules) {
    app.set_unique_wave(rules.unique_wave);
    app.set_block_features(rules.block_features);
    app.set_skip_speed(rules.skip_speed);
    app.set_skip_remix(rules.skip_remix);
    app.set_skip_live(rules.skip_live);
    app.set_stop_at_end(rules.stop_at_end);
    let mut artists = rules.blocked.iter().map(|(id, name)| MenuEntry {
        id: id.as_str().into(), text: name.as_str().into(), ..Default::default()
    }).collect::<Vec<_>>();
    artists.sort_by(|a, b| a.text.as_str().cmp(b.text.as_str()));
    app.set_blocked_artists(ModelRc::from(Rc::new(VecModel::from(artists))));
}

impl State {
    fn mark_entity(&mut self, kind: &str, key: String, liked: bool) {
        let set = match kind {
            "artists" => &mut self.liked_artists,
            "albums" => &mut self.liked_albums,
            _ => &mut self.liked_playlists,
        };
        if liked { set.insert(key); } else { set.remove(&key); }
    }
}

fn sync_rows<T: Clone + 'static>(model: &ModelRc<T>, likes: &std::collections::HashSet<String>, item: fn(&mut T) -> &mut TrackItem) {
    for (i, mut row) in model.iter().enumerate() {
        let t = item(&mut row);
        let liked = likes.contains(t.id.as_str());
        if t.liked != liked {
            t.liked = liked;
            model.set_row_data(i, row);
        }
    }
}

struct State {
    cfg: Config,
    dark: bool,
    uid: String,
    /// Пока пользователь ничего не включил, плеер показывается пустым — как в официальном приложении.
    started: bool,
    wheel: Vec<crate::api::WheelItem>,
    liked_albums: std::collections::HashSet<String>,
    liked_playlists: std::collections::HashSet<String>,
    /// «Смотреть всё»: ключ страницы, её вкладки и выбранная вкладка.
    grid_key: Option<String>,
    grid_titles: HashMap<String, String>,
    grid: Vec<(String, Vec<Card>)>,
    grid_tab: usize,
    net: Option<Net>,
    pins: Vec<Pin>,
    playlists: Vec<Playlist>,
    albums: Vec<Album>,
    coll_shown: Option<Arc<Data>>,
    pl_tab: usize,
    album_tab: usize,
    list_key: Option<String>,
    list_shown: Option<Arc<Data>>,
    // Трек, к которому прокрутить и мягко подсветить после открытия альбома/плейлиста.
    focus_track: Option<String>,
    history: Vec<(Page, Option<String>)>,
    forward: Vec<(Page, Option<String>)>,
    track_id: Option<String>,
    wave_art_track: Option<String>,
    wave_words_for: Option<(String, Vec<String>)>,
    wave_filters: WaveFilters,
    wave_filter_request: u64,
    wave_filters_applying: bool,
    wave_rooms: Vec<crate::api::WaveRoom>,
    wave_room_request: u64,
    toast_timer: Option<Timer>,
    cards: HashMap<String, Vec<Card>>,
    search_shown: Option<Arc<Data>>,
    search_suggestions_shown: Option<Arc<Data>>,
    results_key: Option<String>,
    results_shown: Option<Arc<Data>>,
    results: Vec<Track>,
    search_timer: Option<Timer>,
    quick: quick_actions::QuickState,
    chart: Vec<Track>,
    artist_key: Option<String>,
    artist_shown: Option<Arc<Data>>,
    artist_tracks: Vec<Track>,
    liked_artists: std::collections::HashSet<String>,
    menu_track: Option<Track>,
    /// Только что созданный плейлист: когда откроется, сразу править название.
    rename_key: Option<String>,
    menu_playlists: Vec<Playlist>,
    lyrics_for: Option<String>,
    lyrics_track: Option<String>,
    lyrics: Vec<crate::api::SyncLine>,
    /// Текст без меток времени: все строки видны, прокрутка свободная.
    lyrics_static: bool,
    sc_query: String,
    sc_tracks: Vec<Track>,
    sc_playlists: Vec<crate::sc::ScPlaylist>,
    sc_artists: Vec<crate::sc::ScUser>,
    sc_list_tracks: Vec<Track>,
    sc_list_all: Vec<Track>,
    sc_gen: u64,
    /// Последний запрос для кнопки «Повторить»: (0 поиск, 1 исполнитель, 2 плейлист, 3 лайки, id/текст).
    sc_retry: Option<(u8, String)>,
    sc_timer: Option<Timer>,
    sc_artist_id: Option<String>,
    sc_playlist_id: Option<String>,
    lyric_target: i32,
    lyrics_wheel_timer: Option<Timer>,
    lyrics_mouse_timer: Option<Timer>,
    fs_controls_timer: Option<Timer>,
    queue_snapshot: Option<(Arc<[Track]>, Source)>,
    pending_list: Option<(u64, String, Option<String>)>,
    likes_revision: u64,
    library_revision: u64,
    pending_entities: std::collections::HashSet<String>,
    entity_changes: HashMap<(String, String), bool>,
    blob_src: Option<SharedPixelBuffer<Rgba8Pixel>>,
    blob_requested: bool,
    vibe_key: Option<(bool, Option<[u8; 3]>)>,
    /// Анимация пятна: таймер есть, только пока волна играет на экране.
    trailer: Option<Trailer>,
    downloading: bool,
    /// Активный пульт Яндекс Станции (локальный Glagol WebSocket).
    station: Option<crate::station::Remote>,
    /// Колонки из последнего поиска (для подключения по id из UI).
    station_found: Vec<crate::station::Station>,
    /// После «Вернуть сюда»: id трека и секунда, куда перемотать локальный плеер после загрузки.
    station_resume: Option<(String, f32)>,
    /// id трека Станции, для которого уже запрошена обложка.
    station_cover_id: Option<String>,
    /// Метаданные текущего трека Станции (для большой обложки и исполнителей).
    station_track: Option<Track>,
}

/// Трейлер: треки звучат по 12,5 с с середины, потом следующий.
struct Trailer {
    ids: Vec<String>,
    seeked: Option<String>,
    start: f32,
    seek_at: Option<Instant>,
    done: Option<String>,
    /// Плеер уже переключился на трейлер; до этого чужой трек — не повод его сбрасывать.
    began: bool,
}

const TRAILER_PART: f32 = 12.5;

struct Ctx {
    ui: slint::Weak<AppWindow>,
    /// Лёгкий режим работы: без анимаций, кэши меньше.
    lite: Cell<bool>,
    player: Player,
    discord: Arc<crate::discord::Discord>,
    images: Images,
    lyric_tick: Timer,
    volume_save: Timer,
    eq_save: Timer,
    #[cfg(any(windows, target_os = "macos"))]
    wave_visual: Rc<wave_visual::WaveVisual>,
    #[cfg(target_os = "macos")]
    window_occluded: Cell<bool>,
    tracks: Rc<TrackRows>,
    st: RefCell<State>,
}

thread_local! {
    static CTX: RefCell<Option<Rc<Ctx>>> = const { RefCell::new(None) };
}

fn with_ctx(f: impl FnOnce(&Rc<Ctx>)) {
    let c = CTX.with(|c| c.borrow().clone());
    if let Some(c) = c {
        f(&c);
    }
}

fn rgb(c: [u8; 3]) -> Color {
    Color::from_rgb_u8(c[0], c[1], c[2])
}

fn mmss(secs: f32) -> String {
    let s = secs.max(0.0) as u64;
    format!("{:02}:{:02}", s / 60, s % 60)
}

fn mm_ss(ms: u64) -> String {
    let s = (ms + 500) / 1000;
    format!("{:02}:{:02}", s / 60, s % 60)
}

use crate::net::group_digits;

fn plural<'a>(n: u64, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    let (m10, m100) = (n % 10, n % 100);
    if m10 == 1 && m100 != 11 {
        one
    } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
        few
    } else {
        many
    }
}

/// «4,5 часа», «4 часа», «45 минут» — как в «Любимых исполнителях».
fn listen_time(secs: u64) -> String {
    if secs < 3600 {
        let m = (secs + 30) / 60;
        return format!("{m} {}", plural(m, "минута", "минуты", "минут"));
    }
    let halves = (secs + 900) / 1800;
    let (h, half) = (halves / 2, halves % 2 == 1);
    if half {
        format!("{h},5 часа")
    } else {
        format!("{h} {}", plural(h, "час", "часа", "часов"))
    }
}

fn date_ru(iso: &str) -> String {
    const MONTHS: [&str; 12] = [
        "января", "февраля", "марта", "апреля", "мая", "июня", "июля", "августа", "сентября", "октября", "ноября", "декабря",
    ];
    let mut it = iso.get(..10).unwrap_or("").split('-').map(|p| p.parse::<u32>().unwrap_or(0));
    let (y, m, d) = (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0));
    if m == 0 || m > 12 {
        return String::new();
    }
    let this_year = 1970 + (crate::config::now_secs() / 31_556_952) as u32;
    if y == this_year {
        format!("{d} {}", MONTHS[m as usize - 1])
    } else {
        format!("{d} {} {y}", MONTHS[m as usize - 1])
    }
}

impl Ctx {
    fn ui(&self) -> AppWindow {
        self.ui.upgrade().expect("окно живо")
    }

    /// Ближайший размер обложки для `css` логических пикселей.
    fn size_for(&self, css: f32) -> u32 {
        // Ровно под экран: картинка 1:1 рисуется без сглаживания, а это вдвое быстрее.
        // Адрес на сервере округляет `api::pic`.
        ((css * self.ui().window().scale_factor()).round() as u32).clamp(1, 1000)
    }

    fn toast(self: &Rc<Self>, msg: impl Into<String>) {
        let ui = self.ui();
        ui.global::<App>().set_toast_has_cover(false);
        ui.global::<App>().set_toast(crate::i18n::tr(&msg.into()).into());
        let t = Timer::default();
        let weak = self.ui.clone();
        t.start(TimerMode::SingleShot, Duration::from_secs(4), move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<App>().set_toast(SharedString::new());
            }
        });
        self.st.borrow_mut().toast_timer = Some(t);
    }

    fn sync_player(self: &Rc<Self>) {
        let s = self.player.state();
        let ui = self.ui();
        let app = ui.global::<App>();

        if app.get_page() == Page::Settings {
            app.set_discord_status(self.discord.status().into());
            let mut status = crate::crossfade::models::status();
            if !s.mix_transition.is_empty() && crate::crossfade::models::ready() { status = s.mix_transition.clone(); }
            app.set_automix_status(status.into());
        }
        if s.status == Status::Ready && !app.get_logged_out() && self.st.borrow().net.is_none() && self.st.borrow().uid == s.uid {
            self.on_ready(&s.uid);
        }

        if self.st.borrow().library_revision != s.library_revision {
            self.st.borrow_mut().library_revision = s.library_revision;
            let st = self.st.borrow();
            if let Some(net) = st.net.as_ref() {
                let viewing = app.get_page() == Page::List && st.list_key.as_deref() == Some("likes");
                let pending = st.pending_list.as_ref().is_some_and(|(_, key, _)| key == "likes");
                if viewing || pending { net.refresh("likes"); } else { net.invalidate_idle("likes"); }
                net.refresh("collection");
            }
        }
        if self.st.borrow().likes_revision != s.likes_revision {
            self.st.borrow_mut().likes_revision = s.likes_revision;
            self.sync_likes(&app);
        }
        if let Some((track, liked)) = self.player.take_like_notice() { self.like_notice(&track, liked); }
        if let Some(message) = self.player.take_error() { self.toast(message); }
        // Активный пульт Станции: показываем состояние колонки вместо локального плеера.
        if self.sync_station(&app, &s) {
            return;
        }
        // «Вернуть сюда»: локальный трек загрузился — перематываем на секунду со Станции.
        // Клонируем заранее: `if let self.st.borrow()` держит Ref до конца блока, а внутри нужен borrow_mut.
        let station_resume = self.st.borrow().station_resume.clone();
        if let Some((id, pos)) = station_resume {
            if s.track.as_ref().is_some_and(|t| t.id != id) {
                self.st.borrow_mut().station_resume = None;
            } else if s.track.as_ref().is_some_and(|t| t.id == id) && !s.loading && s.duration > 0.0 {
                self.st.borrow_mut().station_resume = None;
                if (s.position - pos).abs() > 1.5 {
                    self.player.send(Cmd::Seek(pos));
                }
            }
        }
        let (started, volume) = {
            let st = self.st.borrow();
            (st.started, st.cfg.volume)
        };
        app.set_has_track(started && s.track.is_some());
        app.set_playing(s.playing);
        app.set_loading(s.loading);
        let visible = self.window_visible(&ui);
        #[cfg(any(windows, target_os = "macos"))]
        {
            app.set_smooth_progress(
                started && s.playing && !s.loading && visible
                    && s.duration == app.get_duration()
                    && s.track.as_ref().is_some_and(|track| track.id == app.get_track_id().as_str())
                    && (0.0..=0.5).contains(&(s.position - app.get_position())),
            );
        }
        app.set_position(s.position);
        app.set_duration(s.duration);
        app.set_volume(volume);
        app.set_shuffle(s.shuffle);
        app.set_repeat(match s.repeat {
            Repeat::Off => 0,
            Repeat::All => 1,
            Repeat::One => 2,
        });
        app.set_is_wave(s.source.station().is_some());
        // Обычная «Моя волна» подписана просто; всё остальное — «челка» со сбросом.
        let (source_title, context) = match &s.source {
            Source::Wave => ("Моя волна".to_string(), false),
            Source::Seed { header, title, .. } if title.is_empty() => (header.clone(), true),
            Source::Seed { header, title, .. } if header == "Моя волна" => (title.clone(), true),
            Source::Seed { header, title, .. } => (format!("{header} «{title}»"), true),
            Source::Wheel { title, .. } => (title.clone(), !s.source.personal_wave()),
            Source::SharedWave { title, .. } => (title.clone(), true),
            Source::List { title, .. } => (title.clone(), true),
        };
        app.set_source_title(source_title.into());
        app.set_wave_context(context);

        app.set_can_prev(s.track.is_some());
        let playing_now = started && s.playing;
        let track_color = s.track.as_ref().and_then(|t| t.color);
        self.sync_vibe(playing_now, track_color);
        #[cfg(any(windows, target_os = "macos"))]
        {
            let visible = app.get_page() == Page::Wave && !app.get_mini() && !app.get_logged_out() && !app.get_fullscreen()
                && visible;
            let animate = visible && app.get_motion() && sys::animations_enabled();
            self.wave_visual.show(&ui, animate, playing_now, track_color.filter(|_| playing_now), s.volume);
        }

        self.sync_trailer(&s);
        if visible && app.get_fullscreen() && app.get_fs_mode() == 1 {
            self.sync_queue(&s);
        } else if self.st.borrow_mut().queue_snapshot.take().is_some() {
            app.set_queue(ModelRc::default());
        }
        let tid = s.track.as_ref().map(|t| t.id.clone());
        if self.st.borrow().lyrics_track != tid {
            self.st.borrow_mut().lyrics_track = tid;
            self.reset_lyrics();
        }
        self.update_lyric_current(s.position);
        let showing_lyrics = app.get_fullscreen() && app.get_fs_mode() == 2;
        if showing_lyrics {
            self.sync_lyrics();
        }
        if !app.get_fullscreen() && app.get_cover_big().size().width > 0 {
            app.set_cover_big(Image::default());
            self.images.trim();
        }
        self.sync_lyric_timer(showing_lyrics && s.playing && visible);
        let Some(t) = s.track.filter(|_| started) else {
            app.set_track_id(SharedString::new());
            app.set_title(SharedString::new());
            app.set_artists(SharedString::new());
            if self.st.borrow_mut().wave_art_track.take().is_some() {
                app.set_wave_artwork(Image::default());
                app.set_wave_artwork_is_artist(false);
            }
            if self.st.borrow_mut().wave_words_for.take().is_some() {
                app.set_wave_message(WaveMessage::default());
            }
            return;
        };
        if visible && app.get_page() == Page::Wave && !app.get_mini() && !app.get_fullscreen() {
            if cfg!(target_os = "macos") || (cfg!(windows) && app.get_motion()) {
                self.load_wave_artwork(&t);
            }
            if cfg!(target_os = "macos") { self.load_wave_words(&t, &s.source); }
        }
        app.set_liked(if t.id.starts_with("sc:") || t.id.starts_with("yt:") || t.id.starts_with("vk:") { crate::sc::is_liked(&t.id) } else { self.player.is_liked(&t.id) });
        let changed = self.st.borrow().track_id.as_deref() != Some(t.id.as_str());
        if app.get_track_id().as_str() != t.id {
            app.set_track_id(t.id.clone().into());
        }
        if changed {
            if t.id.starts_with("sc:") || t.id.starts_with("yt:") || t.id.starts_with("vk:") {
                crate::sc::history_add(&t);
            }
            self.st.borrow_mut().track_id = Some(t.id.clone());
            app.set_title(t.title.clone().into());
            app.set_artists(t.artists.clone().into());
            let names: Vec<SharedString> = t.artist_list.iter().map(|a| SharedString::from(a.name.as_str())).collect();
            app.set_artist_list(ModelRc::from(Rc::new(VecModel::from(names))));
            let longest = t.artists.split_whitespace().max_by_key(|w| w.chars().count()).unwrap_or("");
            app.set_artists_longest(longest.into());
            app.set_track_version(t.version.clone().into());
            app.set_track_explicit(t.explicit);
            app.set_has_lyrics(crate::anticensor::has_lyrics(&t));
            if let Some(c) = t.color {
                app.set_tint(player_tint(c));
                app.set_accent(rgb(c));
            } else if cfg!(target_os = "macos") {
                app.set_tint(Color::from_rgb_u8(20, 20, 20));
                app.set_accent(Color::from_rgb_u8(255, 255, 0));
            }
            if app.get_fullscreen() {
                self.load_cover_big();
            }
            self.update_artist_current();
            app.set_cover(Image::default());
            if let Some(url) = t.cover_url(self.size_for(96.0)) {
                let weak = self.ui.clone();
                let id = t.id.clone();
                self.images.get(&url, self.size_for(96.0), move |img| {
                    with_ctx(|c| {
                        if c.st.borrow().track_id.as_deref() == Some(id.as_str()) {
                            if let Some(ui) = weak.upgrade() {
                                ui.global::<App>().set_cover(img.clone());
                            }
                        }
                    })
                });
            }
            self.update_list_current();
        } else {
            // Трек тот же, но метаданные могли уточниться после загрузки (реальный автор YouTube).
            app.set_has_lyrics(crate::anticensor::has_lyrics(&t));
            let names: Vec<SharedString> = t.artist_list.iter().map(|a| SharedString::from(a.name.as_str())).collect();
            let same_names = app.get_artist_list().row_count() == names.len()
                && t.artist_list.iter().enumerate().all(|(i, a)| {
                    app.get_artist_list().row_data(i).is_some_and(|s| s.as_str() == a.name)
                });
            if app.get_artists().as_str() != t.artists || !same_names {
                app.set_artists(t.artists.clone().into());
                app.set_artist_list(ModelRc::from(Rc::new(VecModel::from(names))));
                let longest = t.artists.split_whitespace().max_by_key(|w| w.chars().count()).unwrap_or("");
                app.set_artists_longest(longest.into());
                self.update_artist_current();
            }
        }
    }

    fn window_visible(&self, ui: &AppWindow) -> bool {
        let window = ui.window();
        #[cfg(target_os = "macos")]
        if self.window_occluded.get() {
            return false;
        }
        #[cfg(windows)]
        return !window.is_minimized() && sys::is_shown(window);
        #[cfg(not(windows))]
        return !window.is_minimized()
            && window.with_winit_window(|native| native.is_visible()).flatten().unwrap_or(true);
    }

    fn sync_lyric_timer(self: &Rc<Self>, enabled: bool) {
        if !enabled {
            self.lyric_tick.stop();
        } else if !self.lyric_tick.running() {
            let weak = Rc::downgrade(self);
            self.lyric_tick.start(TimerMode::Repeated, Duration::from_millis(50), move || {
                if let Some(ctx) = weak.upgrade() {
                    let ui = ctx.ui();
                    let app = ui.global::<App>();
                    if app.get_fullscreen() && app.get_fs_mode() == 2 && app.get_playing() && ctx.window_visible(&ui) {
                        // На Станции позиция — из состояния колонки, не из локального плеера.
                        let station_pos = ctx.st.borrow().station.as_ref().and_then(|r| {
                            let s = r.state();
                            s.connected.then_some(s.progress)
                        });
                        ctx.update_lyric_current(station_pos.unwrap_or_else(|| ctx.player.position()));
                    } else {
                        ctx.lyric_tick.stop();
                    }
                }
            });
        }
    }

    fn load_wave_artwork(self: &Rc<Self>, track: &Track) {
        let key = track.full_id();
        if self.st.borrow().wave_art_track.as_ref() == Some(&key) {
            return;
        }
        self.st.borrow_mut().wave_art_track = Some(key.clone());
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_wave_artwork(Image::default());
        app.set_wave_artwork_is_artist(false);
        let album_px = self.size_for(300.0);
        if let Some(url) = track.cover_url(album_px) {
            self.set_wave_image(key.clone(), &url, album_px, false);
        }
        if let Some(url) = &track.wave_cutout {
            self.set_wave_image(key, url, self.size_for(480.0), true);
        } else if let Some(net) = self.st.borrow().net.clone() {
            let track = track.clone();
            crate::net::background(move || {
                if let Ok(Some(url)) = net.api.wave_cutout(&track) {
                    let _ = slint::invoke_from_event_loop(move || with_ctx(|ctx| {
                        if ctx.current_session(&net) && ctx.st.borrow().wave_art_track.as_ref() == Some(&key) {
                            ctx.set_wave_image(key, &url, ctx.size_for(480.0), true);
                        }
                    }));
                }
            });
        }
    }

    fn set_wave_image(self: &Rc<Self>, key: String, url: &str, px: u32, is_artist: bool) {
        let weak = Rc::downgrade(self);
        self.images.get(url, px, move |image| {
            let Some(ctx) = weak.upgrade() else { return };
            if ctx.st.borrow().wave_art_track.as_ref() != Some(&key) {
                return;
            }
            let ui = ctx.ui();
            let app = ui.global::<App>();
            if is_artist || !app.get_wave_artwork_is_artist() {
                app.set_wave_artwork(if is_artist { fade_bottom(image) } else { image.clone() });
                app.set_wave_artwork_is_artist(is_artist);
            }
        });
    }

    fn load_wave_words(&self, track: &Track, source: &Source) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let Some(station) = source.station().filter(|_| !source.private_wave()) else {
            if self.st.borrow_mut().wave_words_for.take().is_some() {
                app.set_wave_message(WaveMessage::default());
            }
            return;
        };
        let mut st = self.st.borrow_mut();
        let Some(net) = st.net.clone() else { return };
        let seeds = source.explicit_seeds().map_or_else(|| vec![station.to_owned()], <[String]>::to_vec);
        let request = (track.id.clone(), seeds);
        if st.wave_words_for.as_ref() == Some(&request) {
            return;
        }
        st.wave_words_for = Some(request.clone());
        drop(st);
        app.set_wave_message(WaveMessage::default());
        crate::net::background(move || {
            match net.api.wave_words(&request.0, &request.1) {
                Ok(Some(card)) => {
                    let (title, target) = card.action.unwrap_or_default();
                    let _ = slint::invoke_from_event_loop(move || with_ctx(|ctx| {
                        if ctx.current_session(&net) && ctx.st.borrow().wave_words_for.as_ref() == Some(&request) {
                            ctx.ui().global::<App>().set_wave_message(WaveMessage {
                                text: card.text.into(),
                                action_title: title.into(),
                                action_target: target.into(),
                                fact: card.fact,
                            });
                        }
                    }));
                }
                Ok(None) => {}
                Err(e) => log(format!("Карточка «Моей волны»: {e}")),
            }
        });
    }

    fn current_session(&self, net: &Net) -> bool {
        self.st.borrow().net.as_ref().is_some_and(|active| active.same_session(net))
    }

    fn on_ready(self: &Rc<Self>, uid: &str) {
        let token = self.st.borrow().cfg.token.clone().unwrap_or_default();
        let notify = notifier();
        let net = Net::new(Api::new(&token), uid.to_string(), notify);
        self.st.borrow_mut().net = Some(net.clone());
        self.st.borrow_mut().uid = uid.to_string();
        net.get("collection");

        // Пульт Станции: при запуске всегда ищем колонки в сети и паримся автоматически —
        // сохранённую, а если её нет (или не сохранено ничего) — единственную локальную.
        let saved_station = self.st.borrow().cfg.station_id.clone();
        let token = self.st.borrow().cfg.token.clone().unwrap_or_default();
        let net_station = net.clone();
        let weak = self.ui.clone();
        crate::net::background(move || {
            let found = crate::station::discover(&token);
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                with_ctx(|c| {
                    if !c.current_session(&net_station) {
                        return;
                    }
                    let app = ui.global::<App>();
                    match found {
                        Ok(list) => {
                            let local: Vec<crate::station::Station> = list.iter().filter(|s| s.local()).cloned().collect();
                            let pick = local
                                .iter()
                                .find(|s| s.id == saved_station)
                                .cloned()
                                .or_else(|| if local.len() == 1 { local.first().cloned() } else { None });
                            c.st.borrow_mut().station_found = list;
                            match pick {
                                Some(st) => c.station_connect(&st.id),
                                None if local.is_empty() => {
                                    app.set_station_status("Колонки не найдены. Проверьте, что колонка включена и в той же Wi-Fi сети, что и компьютер.".into());
                                }
                                None => {
                                    app.set_station_status("Найдено несколько колонок — выберите нужную.".into());
                                }
                            }
                        }
                        Err(e) => {
                            log(format!("станция: {e}"));
                            if e == crate::station::NEEDS_RELOGIN {
                                app.set_station_status(e.into());
                            }
                        }
                    }
                });
            });
        });

        let weak = self.ui.clone();
        let api = net.api.clone();
        let uid = uid.to_string();
        let library = net.clone();
        crate::net::background(move || {
            let artists = library.api.liked_artists(&library.uid);
            let albums = library.api.liked_album_ids(&library.uid);
            let playlists = library.api.liked_playlist_keys(&library.uid);
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                if !c.current_session(&library) { return; }
                let mut st = c.st.borrow_mut();
                if let Ok(artists) = artists { st.liked_artists = artists.into_iter().map(|a| a.id).collect(); }
                if let Ok(ids) = albums { st.liked_albums = ids.into_iter().collect(); }
                if let Ok(keys) = playlists { st.liked_playlists = keys.into_iter().collect(); }
                for ((kind, key), liked) in std::mem::take(&mut st.entity_changes) {
                    st.mark_entity(&kind, key, liked);
                }
                drop(st);
                c.sync_entity_likes();
            }));
        });
        crate::net::background(move || {
            let about = api.about();
            let pins = api.pins();
            let wheel = api.wheel();
            let settings = api.account_settings().ok();
            let less_ai = settings.as_ref().and_then(|v| v.get("aiContentReductionEnabled")).and_then(|v| v.as_bool());
            let collection_hue = settings.as_ref().and_then(|v| v.get("userCollectionHue")).and_then(|v| v.as_f64());
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    let Some(ui) = weak.upgrade() else { return };
                    let app = ui.global::<App>();
                    if !c.current_session(&net) { return; }
                    match about {
                        Ok((name, avatar)) => {
                            app.set_login(name.into());
                            if let Some(url) = avatar {
                                let w = weak.clone();
                                let ctx = Rc::downgrade(c);
                                c.images.get(&url, 100, move |img| {
                                    if let Some(ui) = w.upgrade().filter(|_| ctx.upgrade().is_some_and(|c| c.current_session(&net))) {
                                        ui.global::<App>().set_avatar(img.clone());
                                    }
                                });
                            }
                        }
                        Err(e) => log(format!("профиль: {e}")),
                    }
                    match pins {
                        Ok(p) => c.set_pins(p),
                        Err(e) => log(format!("pins: {e}")),
                    }
                    if let Some(on) = less_ai {
                        crate::api::LESS_AI.store(on, std::sync::atomic::Ordering::Relaxed);
                        app.set_less_ai(on);
                    }
                    if app.get_macos() && !app.get_logged_out() && c.st.borrow().uid == uid {
                        let color = collection_hue
                            .filter(|&hue| hue != 0.0)
                            .map(|hue| from_hsl((hue + 280.0).rem_euclid(360.0) as f32, 80.0, 46.0))
                            .unwrap_or_default();
                        app.set_collection_color(color);
                    }
                    match wheel {
                        Ok(w) => c.set_wheel(w),
                        Err(e) => log(format!("wheel: {e}")),
                    }
                })
            });
        });
        let s = self.player.state();
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_plus(s.has_plus);
        if app.get_login().is_empty() {
            app.set_login(s.login.into());
        }
    }

    fn set_pins(self: &Rc<Self>, pins: Vec<Pin>) {
        let items: Vec<PinItem> = pins
            .iter()
            .map(|p| PinItem { title: p.title.clone().into(), subtitle: p.subtitle.clone().into(), cover: Image::default(), round: p.round })
            .collect();
        let model = Rc::new(VecModel::from(items));
        self.ui().global::<App>().set_pins(ModelRc::from(model.clone()));
        let size = self.size_for(40.0);
        for (i, p) in pins.iter().enumerate() {
            if let Some(uri) = &p.cover {
                let m = model.clone();
                self.images.get(&crate::api::pic(uri, size), size, move |img| {
                    if let Some(mut row) = m.row_data(i) {
                        row.cover = img.clone();
                        m.set_row_data(i, row);
                    }
                });
            }
        }
        self.st.borrow_mut().pins = pins;
    }

    fn navigate(self: &Rc<Self>, page: Page, key: Option<String>, remember: bool) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let route = Self::route_of(page, key.as_deref());
        let from = app.get_page();
        if page != Page::ScLogin {
            crate::vk::cancel_login();
        }
        if let Some(net) = self.st.borrow().net.clone() {
            if let Some(k) = key.as_deref() { net.retry_failed(k); }
            match page {
                Page::Collection => net.retry_failed("collection"),
                Page::Search => net.retry_failed("search-landing"),
                _ => {}
            }
        }
        if remember {
            let cur = self.here();
            let mut st = self.st.borrow_mut();
            if st.history.last() != Some(&cur) && (cur.0 != page || cur.1 != key) {
                st.history.push(cur);
                if st.history.len() > 100 {
                    st.history.remove(0);
                }
            }
            st.forward.clear();
        }
        if page != Page::List {
            self.images.cancel_pending();
        }
        app.set_page(page);
        if page != Page::Wave {
            app.set_wave_filters_open(false);
        }
        app.set_hint_open(false);
        app.set_cover_open(false);
        if from != page {
            self.release_page(from);
        }
        app.set_can_back(!self.st.borrow().history.is_empty());
        app.set_can_forward(!self.st.borrow().forward.is_empty());
        ui.global::<Theme>().set_dark(page == Page::Wave || self.st.borrow().dark || app.get_service() != 0);
        match page {
            Page::List => {
                if let Some(k) = key {
                    let same = self.st.borrow().list_key.as_deref() == Some(k.as_str());
                    if !same {
                        self.images.cancel_pending();
                        let mut st = self.st.borrow_mut();
                        st.list_key = Some(k);
                        st.list_shown = None;
                        drop(st);
                        self.tracks.clear();
                        app.set_list_focus(-1);
                        app.set_familiar_albums(ModelRc::default());
                        app.set_list_filter(SharedString::new());
                        app.set_list_edit(0);
                        app.set_list_desc_raw(SharedString::new());
                        app.set_list_title(SharedString::new());
                        app.set_list_desc(SharedString::new());
                        app.set_list_meta(SharedString::new());
                        app.set_list_cover(Image::default());
                    }
                }
                self.refresh_list();
            }
            Page::Collection => self.refresh_collection(),
            Page::Settings => app.set_catalog_count(crate::anticensor::count() as i32),
            Page::Search => {
                self.refresh_search();
                self.refresh_results();
            }
            Page::Artist => {
                if let Some(k) = key {
                    if self.st.borrow().artist_key.as_deref() != Some(k.as_str()) {
                        self.images.cancel_pending();
                        let mut st = self.st.borrow_mut();
                        st.artist_key = Some(k);
                        st.artist_shown = None;
                        drop(st);
                        app.set_ar_name(SharedString::new());
                        app.set_ar_listeners(SharedString::new());
                        app.set_ar_cover(Image::default());
                        app.set_ar_familiar(SharedString::new());
                        app.set_ar_popular(ModelRc::default());
                        for f in [App::set_ar_release, App::set_ar_studio, App::set_ar_albums, App::set_ar_playlists, App::set_ar_compilations, App::set_ar_similar] {
                            f(&app, ModelRc::default());
                        }
                        app.set_ar_tint(Color::from_argb_u8(0, 0, 0, 0));
                    }
                }
                self.refresh_artist();
            }
            Page::Artists => self.refresh_my_artists(),
            Page::Trends | Page::Concerts | Page::Nonmusic => self.refresh_landing(),
            Page::Chart => self.refresh_chart(),
            Page::History => self.enter_history(),
            Page::ScHome | Page::ScLogin => self.sc_refresh_account(),
            Page::ScArtist => {
                let id = key.unwrap_or_default();
                self.sc_load_artist(id);
            }
            Page::ScPlaylist => {
                let id = key.unwrap_or_default();
                self.sc_load_playlist(id);
            }
            Page::ScFavorites => self.sc_load_favorites(),
            Page::ScHistory => self.sc_load_history(),
            Page::ScPlaylists => self.sc_load_playlists(),
            Page::ScSettings => self.sc_load_settings(),
            Page::Grid => {
                if let Some(k) = key {
                    self.st.borrow_mut().grid_key = Some(k);
                }
                self.refresh_grid();
            }
            _ => {}
        }
        // Запоминаем последнюю страницу сервиса, чтобы вернуться на неё при следующем запуске.
        if let Some(route) = route {
            let svc = app.get_service();
            if (0..=3).contains(&svc) {
                let mut st = self.st.borrow_mut();
                if let Some(slot) = st.cfg.last_routes.get_mut(svc as usize) {
                    if *slot != route {
                        *slot = route;
                        st.cfg.save();
                    }
                }
            }
        }
    }

    /// Строка маршрута «page|key» для запоминания страницы (только основные экраны).
    fn route_of(page: Page, key: Option<&str>) -> Option<String> {
        let name = match page {
            Page::Wave => "wave",
            Page::Search => "search",
            Page::Trends => "trends",
            Page::Concerts => "concerts",
            Page::Nonmusic => "nonmusic",
            Page::Collection => "collection",
            Page::List => "list",
            Page::Artist => "artist",
            Page::Artists => "artists",
            Page::Chart => "chart",
            Page::History => "history",
            Page::ScHome => "sc-home",
            Page::ScSearch => "sc-search",
            Page::ScArtist => "sc-artist",
            Page::ScPlaylist => "sc-playlist",
            Page::ScFavorites => "sc-favorites",
            Page::ScHistory => "sc-history",
            Page::ScPlaylists => "sc-playlists",
            Page::ScSettings => "sc-settings",
            _ => return None,
        };
        Some(match key.filter(|k| !k.is_empty()) {
            Some(k) => format!("{name}|{k}"),
            None => name.to_string(),
        })
    }

    fn parse_route(route: &str) -> Option<(Page, Option<String>)> {
        let (name, key) = match route.split_once('|') {
            Some((n, k)) => (n, Some(k.to_string())),
            None => (route, None),
        };
        let page = match name {
            "wave" => Page::Wave,
            "search" => Page::Search,
            "trends" => Page::Trends,
            "concerts" => Page::Concerts,
            "nonmusic" => Page::Nonmusic,
            "collection" => Page::Collection,
            "list" => Page::List,
            "artist" => Page::Artist,
            "artists" => Page::Artists,
            "chart" => Page::Chart,
            "history" => Page::History,
            "sc-home" => Page::ScHome,
            "sc-search" => Page::ScSearch,
            "sc-artist" => Page::ScArtist,
            "sc-playlist" => Page::ScPlaylist,
            "sc-favorites" => Page::ScFavorites,
            "sc-history" => Page::ScHistory,
            "sc-playlists" => Page::ScPlaylists,
            "sc-settings" => Page::ScSettings,
            _ => return None,
        };
        Some((page, key))
    }

    /// Страница принадлежит сервису (чтобы не открыть, например, страницу ВК в Яндекс Музыке).
    fn route_belongs(svc: i32, page: Page, key: Option<&str>) -> bool {
        let sc = matches!(page, Page::ScHome | Page::ScSearch | Page::ScArtist | Page::ScPlaylist | Page::ScFavorites | Page::ScHistory | Page::ScPlaylists | Page::ScSettings);
        match svc {
            0 => !sc,
            1 => sc,
            2 => sc && page != Page::ScHome && page != Page::ScArtist,
            // ВКонтакте: карточка исполнителя `vk:…` тоже своя страница сервиса. Ключ без имени
            // (`vk:{id}` из старых версий) не восстанавливаем: у артист-сущностей ВК он даёт пустую страницу.
            3 => sc && page != Page::ScHome && (page != Page::ScArtist || key.is_some_and(|k| k.starts_with("vk:") && k.contains('|'))),
            _ => false,
        }
    }
    fn refresh_grid(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let Some(key) = self.st.borrow().grid_key.clone() else { return };
        let title = self.st.borrow().grid_titles.get(&key).cloned().unwrap_or_default();
        app.set_grid_title(title.into());
        app.set_grid_tabs(ModelRc::default());
        app.set_grid_cards(ModelRc::default());
        app.set_grid_create(false);
        {
            let mut st = self.st.borrow_mut();
            st.grid.clear();
            st.grid_tab = 0;
        }
        let Some(net) = self.st.borrow().net.clone() else { return };
        let cached = self.st.borrow().cards.get(key.split(':').next().unwrap_or("")).cloned().unwrap_or_default();
        crate::net::background(move || {
            let (block, arg) = key.split_once(':').unwrap_or((key.as_str(), ""));
            let one = |r: Result<Vec<Card>, String>| r.map(|c| vec![(String::new(), c)]);
            let res = match block {
                "playlists" => net.api.collection_tabs("playlists-liked-and-playlists-created"),
                "albums" => net.api.collection_tabs("albums-liked-and-albums-presaved"),
                "ar-studio" => one(net.api.artist_albums(arg, "direct-albums", "year")),
                "ar-albums" => one(net.api.artist_albums(arg, "direct-albums", "rating")),
                "ar-compilations" => one(net.api.artist_albums(arg, "also-albums", "rating")),
                "ar-similar" => one(net.api.similar_artists(arg)),
                _ => Ok(vec![(String::new(), cached)]),
            };
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    if !c.current_session(&net) || c.ui().global::<App>().get_page() != Page::Grid || c.st.borrow().grid_key.as_deref() != Some(key.as_str()) {
                        return;
                    }
                    match res {
                        Ok(tabs) => {
                            c.st.borrow_mut().grid = tabs;
                            c.show_grid_tab();
                        }
                        Err(e) => c.toast(format!("Не удалось загрузить: {e}")),
                    }
                })
            });
        });
    }

    fn show_grid_tab(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let (names, cards, tab, playlists) = {
            let st = self.st.borrow();
            let tab = st.grid_tab.min(st.grid.len().saturating_sub(1));
            // Счётчик — только у выбранной вкладки: «Альбомы • 54».
            let names: Vec<SharedString> = st
                .grid
                .iter()
                .enumerate()
                .map(|(i, (t, items))| if i == tab { format!("{t} • {}", items.len()) } else { t.clone() }.into())
                .collect();
            let cards = st.grid.get(tab).map(|t| t.1.clone()).unwrap_or_default();
            (names, cards, tab, st.grid_key.as_deref() == Some("playlists"))
        };
        app.set_grid_tabs(ModelRc::from(Rc::new(VecModel::from(names))));
        app.set_grid_tab(tab as i32);
        app.set_grid_create(playlists && tab == 0);
        let model = self.card_model("grid", &cards, 204.0);
        app.set_grid_cards(model);
    }

    /// «Исполнители»: топ месяца из коллекции и понравившиеся — отдельным запросом.
    fn refresh_my_artists(self: &Rc<Self>) {
        self.show_my_top();
        let Some(net) = self.st.borrow().net.clone() else { return };
        let uid = self.st.borrow().uid.clone();
        crate::net::background(move || match net.api.liked_artists(&uid) {
            Ok(list) => {
                let _ = slint::invoke_from_event_loop(move || {
                    with_ctx(|c| {
                        if !c.current_session(&net) || c.ui().global::<App>().get_page() != Page::Artists {
                            return;
                        }
                        let cards: Vec<Card> = list
                            .iter()
                            .map(|a| Card {
                                title: a.name.clone(),
                                subtitle: String::new(),
                                year: String::new(),
                                likes: None,
                                covers: a.cover.iter().cloned().collect(),
                                round: true,
                                explicit: false,
                                target: format!("artist:{}", a.id),
                            })
                            .collect();
                        let model = c.card_model("my-artists", &cards, 178.0);
                        c.ui().global::<App>().set_my_artists(model);
                    })
                });
            }
            Err(e) => net.say(format!("Не удалось загрузить исполнителей: {e}")),
        });
    }

    fn show_my_top(self: &Rc<Self>) {
        let Some(data) = self.collection() else { return };
        if let Data::Collection(c) = &*data {
            self.set_top_artists(c);
        }
    }

    fn refresh(self: &Rc<Self>) {
        self.resolve_list();
        self.refresh_quick();
        let said = self.st.borrow().net.as_ref().and_then(|n| n.toast.lock().unwrap().take());
        if let Some((msg, _)) = said {
            self.toast(msg);
        }
        match self.ui().global::<App>().get_page() {
            Page::List => self.refresh_list(),
            Page::Collection => self.refresh_collection(),
            Page::Search => {
                self.refresh_search();
                self.refresh_results();
            }
            Page::Artist => self.refresh_artist(),
            Page::Artists => self.show_my_top(),
            Page::Trends | Page::Concerts | Page::Nonmusic => self.refresh_landing(),
            Page::Chart => self.refresh_chart(),
            Page::History => self.refresh_history(),
            _ => {}
        }
        if self.ui().global::<App>().get_menu_open() {
            self.load_menu_playlists();
        }
    }

    fn refresh_collection(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let Some(net) = self.st.borrow().net.clone() else { return };
        match net.get("collection") {
            None => app.set_coll_loading(true),
            Some(Err(e)) => {
                app.set_coll_loading(false);
                self.toast(format!("Не удалось загрузить коллекцию: {e}"));
            }
            Some(Ok(data)) => {
                app.set_coll_loading(false);
                if self.st.borrow().coll_shown.as_ref().is_some_and(|d| Arc::ptr_eq(d, &data)) {
                    return;
                }
                self.st.borrow_mut().coll_shown = Some(data.clone());
                if let Data::Collection(c) = &*data {
                    self.show_collection(c);
                }
            }
        }
    }

    fn collection(&self) -> Option<Arc<Data>> {
        if let Some(d) = self.st.borrow().coll_shown.clone() {
            return Some(d);
        }
        let net = self.st.borrow().net.clone()?;
        net.get("collection")?.ok()
    }

    fn load_cover<T: Clone + 'static>(&self, model: &Rc<VecModel<T>>, i: usize, uri: Option<&str>, css: f32, set: fn(&mut T, Image)) {
        let Some(uri) = uri else { return };
        let size = self.size_for(css);
        let m = model.clone();
        self.images.get(&crate::api::pic(uri, size), size, move |img| {
            if let Some(mut row) = m.row_data(i) {
                set(&mut row, img.clone());
                m.set_row_data(i, row);
            }
        });
    }

    fn show_collection(self: &Rc<Self>, c: &Collection) {
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_likes_subtitle(tracks_word(c.likes_count).into());
        if let Some(uri) = &c.likes_cover {
            let size = self.size_for(58.0);
            let w = self.ui.clone();
            self.images.get(&crate::api::pic(uri, size), size, move |img| {
                if let Some(ui) = w.upgrade() {
                    ui.global::<App>().set_likes_cover(img.clone());
                }
            });
        }

        let preview = Rc::new(VecModel::from(c.likes_preview.iter().map(|t| self.track_item(t)).collect::<Vec<_>>()));
        app.set_likes_preview(ModelRc::from(preview.clone()));
        for (i, t) in c.likes_preview.iter().enumerate() {
            self.load_cover(&preview, i, t.cover.as_deref(), 40.0, |r, img| r.cover = img);
        }

        self.set_top_artists(c);

        let names = |tabs: Vec<SharedString>| ModelRc::from(Rc::new(VecModel::from(tabs)));
        app.set_playlist_tabs(names(c.playlist_tabs.iter().map(|t| SharedString::from(t.0.as_str())).collect()));
        app.set_album_tabs(names(c.album_tabs.iter().map(|t| SharedString::from(t.0.as_str())).collect()));
        self.show_playlist_tab();
    }

    fn set_top_artists(self: &Rc<Self>, c: &crate::api::Collection) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let top = Rc::new(VecModel::from(
            c.top_artists
                .iter()
                .map(|a| TopArtistItem {
                    name: a.artist.name.clone().into(),
                    cover: Image::default(),
                    rank: a.position.to_string().into(),
                    trend: match (a.position, a.progress.as_str()) {
                        (1, _) => 0,
                        (_, "up") => 2,
                        (_, "down") => 3,
                        (_, "new") => 4,
                        _ => 1,
                    },
                    time: listen_time(a.seconds).into(),
                })
                .collect::<Vec<_>>(),
        ));
        app.set_top_artists(ModelRc::from(top.clone()));
        for (i, a) in c.top_artists.iter().enumerate() {
            self.load_cover(&top, i, a.artist.cover.as_deref(), 191.0, |r, img| r.cover = img);
        }
        self.show_album_tab();
    }

    fn show_playlist_tab(self: &Rc<Self>) {
        let Some(data) = self.collection() else { return };
        let Data::Collection(c) = &*data else { return };
        let tab = self.st.borrow().pl_tab.min(c.playlist_tabs.len().saturating_sub(1));
        let pls = c.playlist_tabs.get(tab).map(|t| t.1.clone()).unwrap_or_default();
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_playlist_tab(tab as i32);
        let model = Rc::new(VecModel::from(
            pls.iter()
                .map(|p| CardItem { title: p.title.clone().into(), ..Default::default() })
                .collect::<Vec<_>>(),
        ));
        app.set_playlists(ModelRc::from(model.clone()));
        for (i, p) in pls.iter().enumerate() {
            self.load_cover(&model, i, p.covers.first().map(|s| s.as_str()), 186.0, |r, img| r.cover = img);
        }
        self.st.borrow_mut().playlists = pls;
    }

    fn show_album_tab(self: &Rc<Self>) {
        let Some(data) = self.collection() else { return };
        let Data::Collection(c) = &*data else { return };
        let tab = self.st.borrow().album_tab.min(c.album_tabs.len().saturating_sub(1));
        let albums = c.album_tabs.get(tab).map(|t| t.1.clone()).unwrap_or_default();
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_album_tab(tab as i32);
        let model = Rc::new(VecModel::from(
            albums
                .iter()
                .map(|a| CardItem { title: a.title.clone().into(), subtitle: a.artists.clone().into(), ..Default::default() })
                .collect::<Vec<_>>(),
        ));
        app.set_albums(ModelRc::from(model.clone()));
        for (i, a) in albums.iter().enumerate() {
            self.load_cover(&model, i, a.cover.as_deref(), 186.0, |r, img| r.cover = img);
        }
        self.st.borrow_mut().albums = albums;
    }

    fn track_item(&self, t: &Track) -> TrackItem {
        Self::make_track_item(&self.player, t)
    }

    fn make_track_item(player: &Player, t: &Track) -> TrackItem {
        // У результатов поиска YouTube длительность в списке неизвестна (0) — берём из
        // уже загруженных метаданных трека; если их ещё нет — пусто, а не «00:00».
        let dur_ms = if t.duration_ms == 0 && t.id.starts_with("yt:") {
            crate::yt::cached_duration_ms(&t.id)
        } else {
            t.duration_ms
        };
        TrackItem {
            id: t.id.clone().into(),
            title: t.title.clone().into(),
            version: t.version.clone().into(),
            artists: t.artists.clone().into(),
            duration: if dur_ms == 0 { String::new() } else { mm_ss(dur_ms) }.into(),
            cover: Image::default(),
            liked: if t.id.starts_with("sc:") || t.id.starts_with("yt:") || t.id.starts_with("vk:") { crate::sc::is_liked(&t.id) } else { player.is_liked(&t.id) },
            explicit: t.explicit,
            available: true,
            artist_names: ModelRc::from(Rc::new(VecModel::from(
                t.artist_list.iter().map(|a| SharedString::from(a.name.as_str())).collect::<Vec<_>>(),
            ))),
        }
    }

    fn refresh_list(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let (net, key) = {
            let st = self.st.borrow();
            (st.net.clone(), st.list_key.clone())
        };
        let (Some(net), Some(key)) = (net, key) else {
            app.set_list_loading(true);
            return;
        };
        match net.get(&key) {
            None => app.set_list_loading(true),
            Some(Err(e)) => {
                app.set_list_loading(false);
                self.toast(format!("Не удалось загрузить: {e}"));
            }
            Some(Ok(data)) => {
                app.set_list_loading(false);
                if self.st.borrow().list_shown.as_ref().is_some_and(|d| Arc::ptr_eq(d, &data)) {
                    return;
                }
                self.st.borrow_mut().list_shown = Some(data.clone());
                if let Data::List(l) = &*data {
                    self.tracks.replace(l.tracks.clone());
                    self.show_list_header(l);
                    self.apply_filter();
                    self.apply_focus();
                }
            }
        }
    }

    fn show_list_header(self: &Rc<Self>, l: &ListData) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let soft = |c: [u8; 3]| Color::from_argb_u8(38, c[0], c[1], c[2]);
        app.set_list_desc(SharedString::new());
        app.set_list_year(SharedString::new());
        app.set_list_likes(SharedString::new());
        app.set_list_label(SharedString::new());
        app.set_list_own(false);
        app.set_list_artist_cover(Image::default());
        app.set_list_tint(Color::from_argb_u8(0, 0, 0, 0));
        match l.kind {
            ListKind::Likes => {
                app.set_list_kind("likes".into());
                app.set_list_kind_label(crate::i18n::tr("Плейлист").into());
                app.set_list_meta(app.get_login());
                app.set_list_tint(Color::from_rgb_u8(217, 217, 217));
            }
            ListKind::Artist => {
                let familiar = self.st.borrow().list_key.as_ref().is_some_and(|k| k.starts_with("familiar:"));
                app.set_list_kind(if familiar { "familiar" } else { "artist" }.into());
                app.set_list_kind_label(crate::i18n::tr(if familiar { "Знакомое вам" } else { "Популярные треки" }).into());
                app.set_familiar_albums(self.card_model("familiar-albums", &l.familiar_albums, 160.0));
                app.set_list_meta(tracks_word(l.tracks.len() as u64).into());
                if let Some(c) = l.artist.as_ref().and_then(|a| a.color) {
                    app.set_list_tint(soft(c));
                }
            }
            ListKind::Album => {
                let a = l.album.as_ref();
                app.set_list_kind("album".into());
                app.set_list_kind_label(crate::i18n::tr(album_kind_word(a.map(|a| a.kind.as_str()).unwrap_or(""))).into());
                app.set_list_meta(a.map(|a| a.artists.clone()).unwrap_or_default().into());
                let names: Vec<SharedString> = a.map(|a| a.artist_list.iter().map(|x| SharedString::from(x.name.as_str())).collect()).unwrap_or_default();
                app.set_list_artists(ModelRc::from(Rc::new(VecModel::from(names))));
                app.set_list_year(a.and_then(|a| a.year).map(|y| y.to_string()).unwrap_or_default().into());
                app.set_list_likes(a.map(|a| group_digits(a.likes)).unwrap_or_default().into());
                app.set_list_label(a.map(|a| a.label.clone()).unwrap_or_default().into());
                app.set_list_liked(a.is_some_and(|a| self.st.borrow().liked_albums.contains(&a.id)));
                if let Some(c) = l.tracks.first().and_then(|t| t.color) {
                    app.set_list_tint(soft(c));
                }
                if let Some(uri) = a.and_then(|a| a.artist_cover.clone()) {
                    let size = self.size_for(20.0);
                    let w = self.ui.clone();
                    self.images.get(&crate::api::pic(&uri, size), size, move |img| {
                        if let Some(ui) = w.upgrade() {
                            ui.global::<App>().set_list_artist_cover(img.clone());
                        }
                    });
                }
            }
            _ => {
                let p = l.playlist.as_ref();
                let date = p.map(|p| date_ru(&p.modified)).unwrap_or_default();
                let mine = p.is_some_and(|p| p.uid == self.st.borrow().uid);
                let raw = p.map(|p| p.description.clone()).unwrap_or_default();
                app.set_list_desc_raw(raw.clone().into());
                let desc = match raw {
                    d if d.is_empty() && mine => format!("{} ...", crate::i18n::tr("Добавить описание")),
                    d => d,
                };
                app.set_list_kind("playlist".into());
                app.set_list_kind_label(crate::i18n::tr("Плейлист").into());
                app.set_list_own(mine);
                if let Some(p) = p {
                    let key = format!("playlist:{}:{}", p.uid, p.kind);
                    app.set_list_liked(self.st.borrow().liked_playlists.contains(&key));
                    if p.likes > 0 {
                        app.set_list_likes(group_digits(p.likes).into());
                    }
                }
                app.set_list_desc(desc.into());
                app.set_list_meta(
                    match p {
                        Some(p) if !date.is_empty() => format!("{} обновил плейлист {date}", p.owner),
                        Some(p) => p.owner.clone(),
                        None => String::new(),
                    }
                    .into(),
                );
                if let Some(c) = p.and_then(|p| p.color) {
                    app.set_list_tint(soft(c));
                }
            }
        }
        app.set_list_title(l.title.clone().into());
        if l.playlist.is_some() && self.st.borrow().rename_key.is_some() && self.st.borrow().rename_key == self.st.borrow().list_key {
            self.st.borrow_mut().rename_key = None;
            app.set_list_edit_request(1);
        }
        app.set_pinned(self.list_target().is_some_and(|t| self.is_pinned(&t)));
        if let Some(uri) = l.covers.first() {
            let size = self.size_for(204.0);
            let weak = self.ui.clone();
            let key = self.st.borrow().list_key.clone();
            self.images.get(&crate::api::pic(uri, size), size, move |img| {
                with_ctx(|c| {
                    if c.st.borrow().list_key == key {
                        if let Some(ui) = weak.upgrade() {
                            ui.global::<App>().set_list_cover(img.clone());
                        }
                    }
                })
            });
        }
    }

    fn list(&self) -> Option<Arc<Data>> {
        self.st.borrow().list_shown.clone()
    }

    fn apply_filter(self: &Rc<Self>) {
        self.tracks.set_query(&self.ui().global::<App>().get_list_filter());
        self.update_list_current();
    }

    /// Прокрутить список к треку, по которому перешли из «Название → альбом», и мягко
    /// подсветить его; через пару секунд подсветка гаснет (фейд — в Slint).
    fn apply_focus(self: &Rc<Self>) {
        let Some(id) = self.st.borrow_mut().focus_track.take() else { return };
        let ui = self.ui();
        let app = ui.global::<App>();
        let Some(i) = self.tracks.position(&id) else {
            app.set_list_focus(-1);
            return;
        };
        app.set_list_focus(i as i32);
        let weak = self.ui.clone();
        Timer::single_shot(Duration::from_millis(2600), move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<App>().set_list_focus(-1);
            }
        });
    }

    fn view_track(&self, i: usize) -> Option<Track> {
        let data = self.list()?;
        let Data::List(l) = &*data else { return None };
        let idx = self.tracks.index(i)?;
        l.tracks.get(idx).cloned()
    }

    fn list_id(l: &ListData) -> String {
        match (&l.playlist, &l.album, &l.artist) {
            (Some(p), _, _) => format!("{}:{}", p.uid, p.kind),
            (_, Some(a), _) => a.id.clone(),
            (_, _, Some(a)) => a.id.clone(),
            _ => "likes".into(),
        }
    }

    fn update_list_current(&self) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let s = self.player.state();
        let cur = (|| {
            let data = self.list()?;
            let Data::List(l) = &*data else { return None };
            let Source::List { id, .. } = &s.source else { return None };
            if *id != Self::list_id(l) {
                return None;
            }
            let tid = &s.track.as_ref()?.id;
            self.tracks.position(tid)
        })();
        app.set_list_current(cur.map(|i| i as i32).unwrap_or(-1));
    }

    fn request_cover(self: &Rc<Self>, i: usize) {
        let Some(row) = self.tracks.row_data(i) else { return };
        if row.cover.size().width > 0 {
            return;
        }
        let Some(t) = self.view_track(i) else { return };
        let size = self.size_for(40.0);
        let Some(url) = t.cover_url(size) else { return };
        let model = self.tracks.clone();
        self.images.get_cancellable(&url, size, move |img| {
            with_ctx(|c| {
                if c.view_track(i).is_some_and(|x| x.id == t.id) {
                    if let Some(mut row) = model.row_data(i) {
                        row.cover = img.clone();
                        model.set_row_data(i, row);
                    }
                }
            })
        });
    }

    fn request_list(self: &Rc<Self>, key: String, selected: Option<String>) {
        let Some(net) = self.st.borrow().net.clone() else { return };
        net.retry_failed(&key);
        self.st.borrow_mut().pending_list = Some((self.player.select(), key, selected));
        self.resolve_list();
    }

    fn resolve_list(self: &Rc<Self>) {
        let Some((request, key, selected)) = self.st.borrow().pending_list.clone() else { return };
        if !self.player.selected(request) {
            self.st.borrow_mut().pending_list = None;
            return;
        }
        let Some(net) = self.st.borrow().net.clone() else { return };
        let Some(result) = net.get(&key) else { return };
        if net.is_loading(&key) { return; }
        self.st.borrow_mut().pending_list = None;
        let data = match result {
            Ok(data) => data,
            Err(e) => return self.toast(format!("Не удалось загрузить: {e}")),
        };
        let Data::List(list) = &*data else { return };
        let start = match selected.as_ref() {
            Some(id) => match list.tracks.iter().position(|t| t.id == *id) {
                Some(index) => index,
                None => return self.toast("Трек недоступен"),
            },
            None => 0,
        };
        if list.tracks.is_empty() { return self.toast("Нет доступных треков"); }
        if list.tracks.get(start).is_some_and(|t| self.station_play(&t.id)) {
            return;
        }
        self.player.send(Cmd::PlayList {
            source: Source::List { kind: list.kind, id: Self::list_id(list), title: list.title.clone() },
            tracks: list.tracks.clone(), start, selected: selected.is_some(),
            after: if list.kind == ListKind::Artist { After::Loop } else { After::Wave(Source::Wave) },
        });
        self.start();
    }

    fn play_list(self: &Rc<Self>, row: i32) {
        let i = row.max(0) as usize;
        let Some(data) = self.list() else { return };
        let Data::List(l) = &*data else { return };
        if l.tracks.is_empty() {
            return;
        }
        if row >= 0 && self.ui().global::<App>().get_list_current() == row {
            if !self.station_toggle() {
                self.player.send(Cmd::PlayPause);
            }
            return;
        }
        let start = self.tracks.index(i).unwrap_or(0);
        if l.tracks.get(start).is_some_and(|t| self.station_play(&t.id)) {
            return;
        }
        let wave = match (&l.playlist, &l.album, &l.artist) {
            (Some(p), _, _) => Source::Seed { station: p.seed(), header: "Моя волна по плейлисту".into(), title: p.title.clone() },
            (_, Some(a), _) => Source::Seed { station: format!("album:{}", a.id), header: "Моя волна по альбому".into(), title: a.title.clone() },
            (_, _, Some(a)) => Source::Seed { station: format!("artist:{}", a.id), header: "Моя волна по исполнителю".into(), title: a.name.clone() },
            _ => Source::Wave,
        };
        self.player.send(Cmd::PlayList {
            source: Source::List { kind: l.kind, id: Self::list_id(l), title: l.title.clone() },
            tracks: l.tracks.clone(),
            selected: row >= 0,
            start,
            after: After::Wave(wave),
        });
        self.start();
    }

    /// Пользователь что-то включил: показать плеер и снять с паузы.
    fn start(self: &Rc<Self>) {
        self.st.borrow_mut().started = true;
        self.player.send(Cmd::Resume);
        self.st.borrow_mut().track_id = None;
        self.sync_player();
    }

    // ---------- Яндекс Станция (пульт Glagol) ----------

    fn station_send(&self, cmd: crate::station::RemoteCmd) -> bool {
        match self.st.borrow().station.as_ref() {
            Some(r) => {
                r.send(cmd);
                true
            }
            None => false,
        }
    }

    /// Отправить трек на Станцию, если пульт активен. true — клик обработан (локально не играем).
    fn station_play(self: &Rc<Self>, track_id: &str) -> bool {
        let remote = self.st.borrow().station.clone();
        let Some(remote) = remote else { return false };
        if track_id.starts_with("sc:") || track_id.starts_with("vk:") || track_id.starts_with("yt:") {
            self.toast("На Станции играют только треки Яндекс Музыки");
            return true;
        }
        // Клик по треку, который уже играет на колонке, — пауза/продолжить.
        let st = remote.state();
        if crate::station::yandex_track_id(&st.track_id).as_deref() == Some(track_id) {
            let cmd = if st.playing { crate::station::RemoteCmd::Pause } else { crate::station::RemoteCmd::Play };
            remote.send(cmd);
            return true;
        }
        remote.send(crate::station::RemoteCmd::PlayTrack { id: track_id.to_string(), offset_secs: 0.0 });
        true
    }

    /// Переключить play/pause: на Станции, если пульт активен. true — команда ушла на колонку.
    fn station_toggle(&self) -> bool {
        let remote = self.st.borrow().station.clone();
        let Some(r) = remote else { return false };
        let cmd = if r.state().playing { crate::station::RemoteCmd::Pause } else { crate::station::RemoteCmd::Play };
        r.send(cmd);
        true
    }

    /// Пульт Станции активен: локальное воспроизведение не запускаем, показываем тост.
    fn station_blocks_local(self: &Rc<Self>) -> bool {
        if self.st.borrow().station.is_some() {
            self.toast("Управление на Яндекс Станции — отключите пульт, чтобы слушать здесь");
            true
        } else {
            false
        }
    }

    fn station_discover(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let Some(token) = self.st.borrow().cfg.token.clone() else {
            app.set_station_status("Войдите в аккаунт Яндекса".into());
            return;
        };
        if app.get_station_busy() {
            return;
        }
        app.set_station_busy(true);
        app.set_station_status("Ищем колонки в локальной сети…".into());
        app.set_station_list(ModelRc::default());
        let weak = self.ui.clone();
        crate::net::background(move || {
            let res = crate::station::discover(&token);
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                with_ctx(|c| {
                    let app = ui.global::<App>();
                    app.set_station_busy(false);
                    match res {
                        Ok(list) => {
                            let items: Vec<StationItem> = list
                                .iter()
                                .map(|s| StationItem { id: s.id.clone().into(), name: s.name.clone().into(), online: s.local() })
                                .collect();
                            let online: Vec<String> = list.iter().filter(|s| s.local()).map(|s| s.id.clone()).collect();
                            c.st.borrow_mut().station_found = list;
                            app.set_station_list(ModelRc::from(Rc::new(VecModel::from(items))));
                            if online.is_empty() {
                                app.set_station_status(
                                    "Колонки не найдены. Проверьте, что колонка включена и в той же Wi-Fi сети, что и компьютер.".into(),
                                );
                            } else if online.len() == 1 {
                                c.station_connect(&online[0]);
                            } else {
                                app.set_station_status("Выберите колонку:".into());
                            }
                        }
                        Err(e) => app.set_station_status(e.into()),
                    }
                });
            });
        });
    }

    fn station_connect(self: &Rc<Self>, id: &str) {
        let station = self.st.borrow().station_found.iter().find(|s| s.id == id).cloned();
        let Some(station) = station else { return };
        let Some(token) = self.st.borrow().cfg.token.clone() else {
            self.toast("Войдите в аккаунт Яндекса");
            return;
        };
        // Если локально что-то играло — переносим трек на колонку и ставим локальный звук на паузу.
        let s = self.player.state();
        let mut transfer: Option<(String, f32)> = None;
        if self.st.borrow().started && s.playing {
            if let Some(t) = s.track.as_ref() {
                if !t.id.starts_with("sc:") && !t.id.starts_with("vk:") && !t.id.starts_with("yt:") {
                    transfer = Some((t.id.clone(), s.position));
                }
            }
            self.player.send(Cmd::PlayPause);
        }
        let remote = crate::station::Remote::connect(token, station.clone());
        if let Some((tid, pos)) = transfer {
            remote.send(crate::station::RemoteCmd::PlayTrack { id: tid, offset_secs: pos });
        }
        {
            let mut st = self.st.borrow_mut();
            st.station = Some(remote);
            st.station_resume = None;
            st.station_cover_id = None;
            st.station_track = None;
            st.cfg.station_id = station.id.clone();
            st.cfg.station_name = station.name.clone();
            st.cfg.save();
        }
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_station_name(station.name.clone().into());
        app.set_station_connected(false);
        app.set_station_active(true);
        app.set_station_open(false);
        app.set_station_status(SharedString::new());
        app.set_station_list(ModelRc::default());
        self.toast(format!("Звук на Станции: {}", station.name));
    }

    fn station_disconnect(self: &Rc<Self>) {
        if let Some(remote) = self.st.borrow_mut().station.take() {
            remote.send(crate::station::RemoteCmd::Disconnect);
        }
        {
            let mut st = self.st.borrow_mut();
            st.station_resume = None;
            st.station_cover_id = None;
            st.station_track = None;
            // Заставляем локальный плеер заново выставить заголовок/обложку в интерфейсе.
            st.track_id = None;
            st.cfg.station_id.clear();
            st.cfg.station_name.clear();
            st.cfg.save();
        }
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_station_name(SharedString::new());
        app.set_station_connected(false);
        app.set_station_active(false);
        app.set_station_status(SharedString::new());
        app.set_station_list(ModelRc::default());
        app.set_track_id(SharedString::new());
    }

    /// «Вернуть сюда»: остановить колонку и продолжить тот же трек с того же места здесь.
    fn station_return(self: &Rc<Self>) {
        let Some(remote) = self.st.borrow_mut().station.take() else { return };
        let st = remote.state();
        remote.send(crate::station::RemoteCmd::StopAndDisconnect);
        {
            // Колонку не забываем: серые наушники в плеер-баре вернут звук обратно на неё.
            let mut s = self.st.borrow_mut();
            s.station_cover_id = None;
            s.station_track = None;
            s.track_id = None;
            s.cfg.save();
        }
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_station_connected(false);
        app.set_station_active(false);
        app.set_station_status(SharedString::new());
        app.set_station_list(ModelRc::default());
        app.set_station_open(false);
        self.toast("Звук снова здесь");

        let Some(track_id) = crate::station::yandex_track_id(&st.track_id) else {
            self.st.borrow_mut().track_id = None;
            return;
        };
        let pos = st.progress.max(0.0);
        let local = self.player.state();
        if local.track.as_ref().is_some_and(|t| t.id == track_id) {
            self.player.send(Cmd::Seek(pos));
            if !local.playing {
                self.player.send(Cmd::PlayPause);
            }
            self.start();
            return;
        }
        let Some(net) = self.st.borrow().net.clone() else { return };
        self.st.borrow_mut().station_resume = Some((track_id.clone(), pos));
        crate::net::background(move || {
            let res = net.api.tracks(std::slice::from_ref(&track_id));
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    if !c.current_session(&net) {
                        return;
                    }
                    match res {
                        Ok(mut tracks) if !tracks.is_empty() => {
                            let track = tracks.remove(0);
                            c.player.send(Cmd::PlayList {
                                source: Source::List { kind: ListKind::Tracks, id: "station".into(), title: "Яндекс Станция".into() },
                                tracks: vec![track].into(),
                                start: 0,
                                selected: true,
                                after: After::Loop,
                            });
                            c.start();
                        }
                        _ => {
                            c.st.borrow_mut().station_resume = None;
                            c.toast("Не удалось вернуть трек со Станции");
                        }
                    }
                });
            });
        });
    }

    /// Переключить звук с наушников обратно на сохранённую Станцию (серая иконка в плеер-баре).
    fn station_switch(self: &Rc<Self>) {
        if self.st.borrow().station.is_some() {
            return;
        }
        let saved = self.st.borrow().cfg.station_id.clone();
        if saved.is_empty() {
            self.ui().global::<App>().set_station_open(true);
            self.station_discover();
            return;
        }
        // Клонируем заранее: `if let self.st.borrow()` держит Ref до конца блока, а station_connect берёт borrow_mut.
        let known = self.st.borrow().station_found.iter().find(|s| s.id == saved).cloned();
        if let Some(st) = known {
            self.station_connect(&st.id);
            return;
        }
        let Some(token) = self.st.borrow().cfg.token.clone() else {
            self.toast("Войдите в аккаунт Яндекса");
            return;
        };
        let weak = self.ui.clone();
        crate::net::background(move || {
            let found = crate::station::discover(&token).map(|list| list.into_iter().find(|s| s.id == saved && s.local()));
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                with_ctx(|c| match found {
                    Ok(Some(st)) => {
                        c.st.borrow_mut().station_found = vec![st.clone()];
                        c.station_connect(&st.id);
                    }
                    Ok(None) => c.toast("Колонка не найдена в локальной сети"),
                    Err(e) => {
                        ui.global::<App>().set_station_status(e.clone().into());
                        c.toast(e);
                    }
                });
            });
        });
    }

    /// Пока пульт активен, интерфейс показывает состояние колонки, а локальный звук молчит.
    fn sync_station(self: &Rc<Self>, app: &App<'_>, s: &crate::player::Shared) -> bool {
        let Some(remote) = self.st.borrow().station.clone() else {
            if app.get_station_active() {
                app.set_station_active(false);
            }
            return false;
        };
        let st = remote.state();
        app.set_station_name(remote.name().into());
        app.set_station_connected(st.connected);
        app.set_station_active(true);
        if !st.connected {
            return false;
        }
        if s.playing {
            self.player.send(Cmd::PlayPause);
        }
        app.set_has_track(true);
        app.set_playing(st.playing);
        app.set_loading(false);
        app.set_smooth_progress(false);
        app.set_position(st.progress);
        app.set_duration(st.duration);
        app.set_volume(st.volume);
        app.set_can_prev(true);
        app.set_is_wave(false);
        app.set_source_title("Яндекс Станция".into());
        app.set_wave_context(false);
        let tid = crate::station::yandex_track_id(&st.track_id).unwrap_or_else(|| st.track_id.clone());
        if app.get_track_id().as_str() != tid {
            app.set_track_id(tid.clone().into());
            app.set_title(st.title.clone().into());
            app.set_artists(st.subtitle.clone().into());
            // Исполнитель из Glagol `subtitle` — сразу, чтобы имя было видно до загрузки метаданных.
            let sub = st.subtitle.trim();
            let names: Vec<SharedString> = if sub.is_empty() { Vec::new() } else { vec![SharedString::from(sub)] };
            app.set_artist_list(ModelRc::from(Rc::new(VecModel::from(names))));
            let longest = sub.split_whitespace().max_by_key(|w| w.chars().count()).unwrap_or("");
            app.set_artists_longest(longest.into());
            app.set_track_version(SharedString::new());
            app.set_track_explicit(false);
            app.set_liked(false);
            app.set_has_lyrics(false);
            app.set_cover(Image::default());
            app.set_cover_big(Image::default());
            self.st.borrow_mut().station_track = None;
            if !tid.is_empty() {
                self.station_cover(&tid);
            }
        }
        // Текст песни для трека Станции (полноэкранный режим «текст»).
        if self.st.borrow().lyrics_track.as_deref() != Some(tid.as_str()) {
            self.st.borrow_mut().lyrics_track = Some(tid.clone());
            self.reset_lyrics();
        }
        self.update_lyric_current(st.progress);
        let showing_lyrics = app.get_fullscreen() && app.get_fs_mode() == 2;
        if showing_lyrics {
            self.sync_lyrics();
        }
        let ui = self.ui();
        let visible = self.window_visible(&ui);
        self.sync_lyric_timer(showing_lyrics && st.playing && visible);
        true
    }

    /// Догрузить название/исполнителя/обложку трека, который сейчас играет на Станции.
    fn station_cover(self: &Rc<Self>, track_id: &str) {
        let Some(net) = self.st.borrow().net.clone() else { return };
        self.st.borrow_mut().station_cover_id = Some(track_id.to_string());
        let id = track_id.to_string();
        let weak = self.ui.clone();
        crate::net::background(move || {
            let Ok(tracks) = net.api.tracks(std::slice::from_ref(&id)) else { return };
            let Some(t) = tracks.into_iter().next() else { return };
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    if c.st.borrow().station_cover_id.as_deref() != Some(t.id.as_str()) {
                        return;
                    }
                    c.st.borrow_mut().station_track = Some(t.clone());
                    if let Some(ui) = weak.upgrade() {
                        let app = ui.global::<App>();
                        if app.get_track_id().as_str() == t.id {
                            app.set_title(t.title.clone().into());
                            app.set_artists(t.artists.clone().into());
                            let names: Vec<SharedString> =
                                t.artist_list.iter().map(|a| SharedString::from(a.name.as_str())).collect();
                            app.set_artist_list(ModelRc::from(Rc::new(VecModel::from(names))));
                            let longest = t.artists.split_whitespace().max_by_key(|w| w.chars().count()).unwrap_or("");
                            app.set_artists_longest(longest.into());
                            app.set_track_version(t.version.clone().into());
                            app.set_track_explicit(t.explicit);
                            app.set_liked(if t.id.starts_with("sc:") || t.id.starts_with("yt:") || t.id.starts_with("vk:") {
                                crate::sc::is_liked(&t.id)
                            } else {
                                c.player.is_liked(&t.id)
                            });
                            app.set_has_lyrics(crate::anticensor::has_lyrics(&t));
                            if let Some(color) = t.color {
                                app.set_tint(player_tint(color));
                                app.set_accent(rgb(color));
                            }
                            c.update_artist_current();
                            if app.get_fullscreen() {
                                c.load_cover_big();
                            }
                        }
                    }
                    let px = c.size_for(96.0);
                    if let Some(url) = t.cover_url(px) {
                        let weak = weak.clone();
                        let tid = t.id.clone();
                        c.images.get(&url, px, move |img| {
                            with_ctx(|c| {
                                if c.st.borrow().station_cover_id.as_deref() == Some(tid.as_str()) {
                                    if let Some(ui) = weak.upgrade() {
                                        ui.global::<App>().set_cover(img.clone());
                                    }
                                }
                            });
                        });
                    }
                });
            });
        });
    }

    fn set_wheel(self: &Rc<Self>, items: Vec<crate::api::WheelItem>) {
        let model = Rc::new(VecModel::from(
            items
                .iter()
                .map(|w| WheelEntry {
                    name: w.name.clone().into(),
                    description: w.description.clone().into(),
                    cover: Image::default(),
                    round: w.round,
                    playable: matches!(&w.action, WheelAction::Play(_)),
                })
                .collect::<Vec<_>>(),
        ));
        self.ui().global::<App>().set_wheel(ModelRc::from(model.clone()));
        for (i, w) in items.iter().enumerate() {
            self.load_cover(&model, i, w.cover.as_deref(), 80.0, |r, img| r.cover = img);
        }
        self.st.borrow_mut().wheel = items;
    }

    fn play_wheel(self: &Rc<Self>, i: usize) {
        let Some(w) = self.st.borrow().wheel.get(i).cloned() else { return };
        match w.action {
            WheelAction::Play(seeds) => {
                if self.station_blocks_local() {
                    return;
                }
                let source = if seeds == [crate::api::WAVE] {
                    Source::Wave
                } else {
                    Source::Wheel { seeds, title: w.name }
                };
                self.player.send(Cmd::Wave(source));
                self.start();
            }
            WheelAction::Album(id) => self.navigate(Page::List, Some(format!("album:{id}")), true),
            WheelAction::SharedWave => self.open_wave_rooms(),
            WheelAction::Settings => self.open_wave_filters(),
        }
    }

    fn open_wave_filters(&self) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if self.st.borrow().wave_filters_applying {
            app.set_wave_filters_open(true);
            return;
        }
        let (api, generation) = {
            let mut st = self.st.borrow_mut();
            let Some(api) = st.net.as_ref().map(|net| net.api.clone()) else { return };
            st.wave_filter_request += 1;
            st.wave_filters = WaveFilters::default();
            (api, st.wave_filter_request)
        };
        app.set_wave_filters_open(true);
        app.set_wave_filters_loading(true);
        app.set_wave_filter_groups(ModelRc::default());
        app.set_wave_filters_error(SharedString::new());
        let source = self.player.state().source;
        std::thread::spawn(move || {
            let seeds = match &source {
                Source::Seed { station, .. } => Some(std::slice::from_ref(station)),
                _ => source.explicit_seeds().filter(|_| !source.private_wave()),
            };
            let result = api.wave_filters(seeds);
            let _ = slint::invoke_from_event_loop(move || with_ctx(|ctx| {
                let ui = ctx.ui();
                let app = ui.global::<App>();
                if ctx.st.borrow().wave_filter_request != generation || !app.get_wave_filters_open() {
                    return;
                }
                app.set_wave_filters_loading(false);
                match result {
                    Ok(settings) => {
                        ctx.st.borrow_mut().wave_filters = settings;
                        ctx.show_wave_filters();
                    }
                    Err(e) => {
                        log(format!("Настройки «Моей волны»: {e}"));
                        app.set_wave_filters_error(crate::i18n::tr("Не удалось загрузить настройки").into());
                    }
                }
            }));
        });
    }

    fn show_wave_filters(&self) {
        let groups = self.st.borrow().wave_filters.groups.iter().map(|group| {
            let options = group.options.iter().enumerate().map(|(i, (name, _))| WaveFilterOption {
                label: name.clone().into(),
                selected: group.selected == Some(i),
            }).collect::<Vec<_>>();
            WaveFilterGroup {
                title: group.title.clone().into(),
                options: ModelRc::from(Rc::new(VecModel::from(options))),
            }
        }).collect::<Vec<_>>();
        self.ui().global::<App>().set_wave_filter_groups(ModelRc::from(Rc::new(VecModel::from(groups))));
    }

    fn select_wave_filter(&self, group: i32, option: i32) {
        if self.ui().global::<App>().get_wave_filters_loading() {
            return;
        }
        let (Ok(group), Ok(option)) = (usize::try_from(group), usize::try_from(option)) else { return };
        let mut st = self.st.borrow_mut();
        let Some(group) = st.wave_filters.groups.get_mut(group) else { return };
        if option >= group.options.len() {
            return;
        }
        group.selected = (group.selected != Some(option)).then_some(option);
        drop(st);
        self.show_wave_filters();
    }

    fn apply_wave_filters(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let st = self.st.borrow();
        if st.wave_filters.groups.is_empty() || app.get_wave_filters_loading() || !app.get_wave_filters_open() {
            return;
        }
        let seeds = st.wave_filters.selected_seeds();
        let title = if personal_wave_seeds(&seeds) {
            "Моя волна".to_owned()
        } else {
            st.wave_filters.context_title().map_or_else(|| app.get_source_title().to_string(), str::to_owned)
        };
        let generation = st.wave_filter_request;
        drop(st);
        self.st.borrow_mut().wave_filters_applying = true;
        app.set_wave_filters_loading(true);
        app.set_wave_filters_error(SharedString::new());
        let finish = Box::new(move |result| {
            let _ = slint::invoke_from_event_loop(move || with_ctx(|ctx| {
                if ctx.st.borrow().wave_filter_request != generation {
                    return;
                }
                ctx.st.borrow_mut().wave_filters_applying = false;
                let ui = ctx.ui();
                let app = ui.global::<App>();
                app.set_wave_filters_loading(false);
                match result {
                    Ok(()) => {
                        app.set_wave_filters_open(false);
                        ctx.start();
                    }
                    Err(error) => {
                        log(format!("Настройки «Моей волны»: {error}"));
                        let message = crate::i18n::tr("Не удалось применить настройки");
                        if app.get_wave_filters_open() {
                            app.set_wave_filters_error(message.into());
                        } else {
                            ctx.toast(message);
                        }
                    }
                }
            }));
        });
        self.player.send(Cmd::SetWaveFilters { source: Source::Wheel { seeds, title }, finish });
    }

    fn open_pin(self: &Rc<Self>, i: usize) {
        let Some(pin) = self.st.borrow().pins.get(i).cloned() else { return };
        let (kind, arg) = pin.target.split_once(':').unwrap_or(("", ""));
        match kind {
            "album" | "playlist" => self.navigate(Page::List, Some(pin.target.clone()), true),
            "station" => {
                if self.station_blocks_local() { return; }
                self.player.send(Cmd::Wave(Source::Seed { station: arg.to_string(), header: pin.subtitle.clone(), title: pin.title.clone() }));
                self.start();
                self.navigate(Page::Wave, None, true);
            }
            "artist" => self.navigate(Page::Artist, Some(pin.target.clone()), true),
            _ => {}
        }
    }
}

/// Масштаб как у оригинала: начиная с 1920 CSS-пикселей ширины корневой шрифт
/// `0.75rem + 0.3vw`, и всё, что задано в rem, растёт вместе с ним.
fn apply_ui_scale(ui: &AppWindow) {
    rescale(ui, false);
}

/// `force` — после переноса на монитор с другим масштабом: размер и масштаб окна пересылаются
/// Slint заново, даже если масштаб совпал, и окно перерисовывается целиком. Иначе после
/// переноса могла остаться недорисованная часть окна (#16).
fn rescale(ui: &AppWindow, force: bool) {
    let w = ui.window();
    let phys = w.size();
    if phys.width == 0 || phys.height == 0 {
        return;
    }
    let base = std::env::var("SLINT_SCALE_FACTOR").ok().and_then(|s| s.parse::<f32>().ok()).unwrap_or_else(|| sys::scale(ui.window()));
    let css_w = phys.width as f32 / base;
    let k = if css_w >= 1920.0 { (12.0 + 0.003 * css_w) / 16.0 } else { 1.0 };
    let target = base * k;
    ui.global::<App>().set_ui_scale(k);
    ui.global::<App>().set_dpr(target);
    if !force && (w.scale_factor() - target).abs() < 0.001 {
        return;
    }
    w.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: target });
    w.dispatch_event(slint::platform::WindowEvent::Resized { size: phys.to_logical(target) });
    if force {
        full_repaint(ui);
    }
}

/// Перерисовать окно целиком, а не только изменившиеся места. Кадр выводится в окно через GDI,
/// и часть окна за краем экрана при этом отсекается: если окно потом вернуть на экран, там
/// осталась бы пустота или старый кадр (#16).
fn full_repaint(ui: &AppWindow) {
    ui.global::<App>().set_repaint(true);
    let weak = ui.as_weak();
    Timer::single_shot(Duration::from_millis(50), move || {
        if let Some(ui) = weak.upgrade() {
            ui.global::<App>().set_repaint(false);
        }
    });
}

thread_local! {
    static LAST_CURSOR: std::cell::Cell<slint::LogicalPosition> = const { std::cell::Cell::new(slint::LogicalPosition::new(0.0, 0.0)) };
}

/// На Linux окно двигает и тянет за край сам композитор, и отпускание кнопки до нас не доходит.
/// Slint так и считает левую зажатой и отдаёт все клики полосе заголовка, а та снова начинает
/// перетаскивание (#17). Отпускаем кнопку за него. Не прямо здесь: мы внутри обработки нажатия.
fn release_after_system_drag(ui: &AppWindow) {
    #[cfg(target_os = "linux")]
    {
        let weak = ui.as_weak();
        Timer::single_shot(Duration::ZERO, move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().dispatch_event(slint::platform::WindowEvent::PointerReleased {
                    position: LAST_CURSOR.get(),
                    button: slint::platform::PointerEventButton::Left,
                });
            }
        });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = ui;
}

/// На Windows системный move-loop забирает отпускание кнопки; после него досылаем PointerReleased,
/// чтобы Slint не остался с «зажатой» мышью (иначе следующие клики ведут себя странно).
#[cfg(target_os = "windows")]
fn release_after_windows_drag(ui: &AppWindow) {
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
        std::thread::sleep(Duration::from_millis(30));
        while unsafe { GetAsyncKeyState(VK_LBUTTON as i32) } as u16 & 0x8000 != 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().dispatch_event(slint::platform::WindowEvent::PointerReleased {
                    position: LAST_CURSOR.get(),
                    button: slint::platform::PointerEventButton::Left,
                });
            }
        });
    });
}

thread_local! {
    static MOVED: Timer = Timer::default();
}

/// Окно сдвинули: перерисовать целиком, когда его перестанут двигать.
fn after_move() {
    MOVED.with(|t| {
        t.start(TimerMode::SingleShot, Duration::from_millis(150), || with_ctx(|c| full_repaint(&c.ui())));
    });
}

/// Окно перенесли на монитор с другим масштабом. Пока его тащат, Windows может прислать
/// смену масштаба несколько раз, поэтому пересчёт ещё раз — когда всё уляжется.
fn after_dpi_change() {
    for ms in [0, 300] {
        Timer::single_shot(Duration::from_millis(ms), || with_ctx(|c| rescale(&c.ui(), true)));
    }
}

/// Чат поддержки, как `createSupportChatUrl` оригинала.
const SUPPORT_CHAT: &str =
    "https://yandex.ru/chat?context=%7B%22entrypoint%22%3A%22web_desktop%22%7D#/user/ee219503-b69b-9484-405b-6877a510e13c";

fn quit() {
    let _ = slint::quit_event_loop();
}

/// Обычное окно перед мини-плеером, место плашки и последний размер неразвёрнутого окна.
#[derive(Default)]
struct Places {
    normal: Cell<Option<(Option<slint::PhysicalPosition>, slint::PhysicalSize, bool)>>,
    mini: Cell<Option<slint::PhysicalPosition>>,
    restored: Cell<Option<slint::PhysicalSize>>,
}

/// Место окна на экране; Wayland его приложению не сообщает.
fn window_pos(w: &slint::Window) -> Option<slint::PhysicalPosition> {
    w.with_winit_window(|ww| ww.outer_position().ok()).flatten().map(|p| slint::PhysicalPosition::new(p.x, p.y))
}

fn save_places(ui: &AppWindow, places: &Places) {
    let w = ui.window();
    if !sys::created(w) || w.is_minimized() {
        return;
    }
    let mini = ui.global::<App>().get_mini();
    if mini {
        places.mini.set(window_pos(w).or(places.mini.get()));
    }
    let normal = if mini { places.normal.get() } else { Some((window_pos(w), w.size(), w.is_maximized())) };
    with_ctx(|c| {
        let mut st = c.st.borrow_mut();
        let cfg = &mut st.cfg;
        if let Some((pos, size, max)) = normal {
            if let Some(p) = pos {
                cfg.window_pos = Some([p.x, p.y]);
            }
            if let Some(s) = if max { places.restored.get() } else { Some(size) } {
                cfg.window_size = Some([s.width, s.height]);
            }
            cfg.window_maximized = max;
        }
        cfg.mini_pos = places.mini.get().map(|p| [p.x, p.y]);
        cfg.save();
    });
}

/// Вернуть окно на экран, если его монитор с прошлого раза отключили.
fn keep_on_screen(w: &slint::Window) {
    let fix = w
        .with_winit_window(|ww| {
            let p = ww.outer_position().ok()?;
            let seen = ww.available_monitors().any(|m| {
                let (mp, ms) = (m.position(), m.size());
                (mp.x..mp.x + ms.width as i32).contains(&(p.x + 100)) && (mp.y..mp.y + ms.height as i32).contains(&(p.y + 20))
            });
            if seen {
                return None;
            }
            let m = ww.primary_monitor().or_else(|| ww.available_monitors().next())?;
            let (mp, ms, s) = (m.position(), m.size(), ww.outer_size());
            let x = mp.x + (ms.width as i32 - s.width as i32).max(0) / 2;
            let y = mp.y + (ms.height as i32 - s.height as i32).max(0) / 2;
            Some(slint::PhysicalPosition::new(x, y))
        })
        .flatten();
    if let Some(p) = fix {
        w.set_position(p);
    }
}

/// Показать окно: при запуске в трей оно ещё не создано, после закрытия в трей — спрятано.
fn reveal(ui: &AppWindow) {
    let first = !sys::created(ui.window());
    if let Err(e) = ui.show() {
        log(format!("окно не показалось: {e}"));
        return;
    }
    finish_reveal(ui.as_weak(), first, 0);
}

/// Режим работы: анимации в интерфейсе и размер кэша глифов Skia.
fn apply_mode(ui: &AppWindow, lite: bool) {
    ui.global::<App>().set_motion(!lite);
    // Кэш глифов по умолчанию 2 МБ. В «Плавном» крупный текст песни и анимация масштаба
    // строки его вытесняют, и тогда весь текст растеризуется заново в каждом кадре.
    skia_safe::graphics::set_font_cache_limit(if lite { 2 << 20 } else { 8 << 20 });
}

/// Окно winit создаётся не сразу после `show()` (до запуска цикла событий и с OpenGL),
/// поэтому масштаб и прочее применяются, когда окно появится.
fn finish_reveal(weak: slint::Weak<AppWindow>, first: bool, tries: u32) {
    let Some(ui) = weak.upgrade() else { return };
    if !sys::created(ui.window()) {
        if tries < 100 {
            Timer::single_shot(Duration::from_millis(20), move || finish_reveal(weak, first, tries + 1));
        }
        return;
    }
    if first {
        apply_ui_scale(&ui);
        sys::prepare(ui.window());
        keep_on_screen(ui.window());
    }
    sys::raise(ui.window());
}

fn notifier() -> Arc<dyn Fn() + Send + Sync> {
    let pending = Arc::new(AtomicBool::new(false));
    Arc::new(move || {
        if pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let pending = pending.clone();
        let _ = slint::invoke_from_event_loop(move || {
            pending.store(false, Ordering::Release);
            with_ctx(|c| {
                c.sync_player();
                c.refresh();
            });
        });
    })
}

fn load_assets() -> Option<Sprite> {
    let mut src = crate::assets::Source::open();
    if matches!(src, crate::assets::Source::Web(_)) {
        log("официальное приложение не найдено — шрифты и иконки из веб-версии");
    }
    if !crate::assets::register_fonts(&mut src) {
        log("шрифты YS Text не найдены — будет системный шрифт");
    }
    Sprite::load(&mut src)
}

thread_local! {
    /// Найденный новый релиз — для кнопки «Обновить».
    static UPDATE: RefCell<Option<crate::update::Release>> = const { RefCell::new(None) };
}

/// Ручная проверка обновлений уже идёт (одна за раз).
static UPDATE_CHECKING: AtomicBool = AtomicBool::new(false);

/// Проверка обновлений в фоне (первая — через 10 с после запуска) и кнопка «Обновить» в тосте.
fn start_updates(ui: &AppWindow) {
    let weak = ui.as_weak();
    ui.global::<App>().on_update_check(move || {
        let Some(ui) = weak.upgrade() else { return };
        if UPDATE_CHECKING.swap(true, Ordering::AcqRel) {
            return;
        }
        ui.global::<App>().set_update_checking(true);
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            let res = crate::update::check();
            let sent = slint::invoke_from_event_loop(move || {
                UPDATE_CHECKING.store(false, Ordering::Release);
                let Some(ui) = weak.upgrade() else { return };
                let app = ui.global::<App>();
                app.set_update_checking(false);
                match res {
                    Ok(None) => app.set_update_status(format!("Установлена последняя версия ({})", env!("CARGO_PKG_VERSION")).into()),
                    Ok(Some(r)) => {
                        app.set_update_status(format!("Доступна версия {}", r.version).into());
                        app.set_update_version(r.version.clone().into());
                        UPDATE.with(|u| *u.borrow_mut() = Some(r));
                    }
                    Err(e) => app.set_update_status(format!("Не удалось проверить: {e}").into()),
                }
            });
            if sent.is_err() {
                UPDATE_CHECKING.store(false, Ordering::Release);
            }
        });
    });
    if !crate::update::AVAILABLE {
        return;
    }
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(10));
        loop {
            if !crate::update::ENABLED.load(Ordering::Relaxed) || UPDATE_CHECKING.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(60));
                continue;
            }
            match crate::update::check() {
                Ok(Some(r)) => {
                    let weak = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            ui.global::<App>().set_update_version(r.version.clone().into());
                            UPDATE.with(|u| *u.borrow_mut() = Some(r));
                        }
                    });
                }
                Ok(None) => {}
                Err(e) => log(format!("обновления: {e}")),
            }
            std::thread::sleep(crate::update::POLL);
        }
    });
    ui.global::<App>().on_update_changes(|| {
        if let Some(r) = UPDATE.with(|u| u.borrow().clone()) {
            sys::open_url(&r.page);
        }
    });
    ui.global::<App>().on_update_install(|| {
        let Some(r) = UPDATE.with(|u| u.borrow().clone()) else { return };
        // В релизе нет exe — обновить можно только руками, ведём на страницу.
        if r.exe.is_none() {
            sys::open_url(&r.page);
            return;
        }
        with_ctx(|c| c.ui().global::<App>().set_update_busy(true));
        std::thread::spawn(move || {
            let res = crate::update::install(&r).and_then(|exe| crate::update::relaunch(&exe));
            let _ = slint::invoke_from_event_loop(move || match res {
                // Новая версия ждёт, пока мы закроемся.
                Ok(()) => quit(),
                Err(e) => {
                    log(format!("обновление: {e}"));
                    with_ctx(|c| {
                        c.ui().global::<App>().set_update_busy(false);
                        c.toast(format!("Не удалось обновить: {e}"));
                    });
                    sys::open_url(&r.page);
                }
            });
        });
    });
}

/// Иконки меню профиля: из кэша сразу, иначе скачиваются в фоне и подставляются, когда готовы.
fn load_id_icons(ui: &AppWindow) {
    fn apply(ui: &AppWindow, svgs: &crate::yandex_id::Svgs) {
        let icons = ui.global::<Icons>();
        let img = |name: &str| {
            svgs.get(name).and_then(|s| Image::load_from_svg_data(s.as_bytes()).ok()).unwrap_or_default()
        };
        icons.set_id_logo(img("logo"));
        icons.set_id_logo_dark(img("logo-dark"));
        icons.set_id_check(img("check"));
        icons.set_id_close(img("close"));
        icons.set_id_account(img("id"));
        icons.set_id_settings(img("settings"));
        icons.set_id_support(img("support"));
        icons.set_id_language(img("language"));
        icons.set_id_appearance(img("appearance"));
        icons.set_id_dark(img("dark"));
        icons.set_id_system(img("system"));
    }
    if let Some(svgs) = crate::yandex_id::cached() {
        apply(ui, &svgs);
        return;
    }
    let weak = ui.as_weak();
    std::thread::spawn(move || match crate::yandex_id::download() {
        Ok(svgs) => {
            crate::yandex_id::save(&svgs);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    apply(&ui, &svgs);
                }
            });
        }
        Err(e) => log(format!("Яндекс ID: {e}")),
    });
}

fn set_icons(ui: &AppWindow, sprite: &Sprite) {
    let icons = ui.global::<Icons>();
    let none = HashMap::new();
    let get = |id: &str| sprite.image(id, &none);
    let light_vars = HashMap::from([("--ym-logo-color-primary-back", "#000"), ("--ym-logo-text-color", "#000"), ("currentColor", "#fe0")]);
    let dark_vars = HashMap::from([("--ym-logo-color-primary-back", "transparent"), ("--ym-logo-text-color", "#ff0"), ("currentColor", "#ff0")]);
    icons.set_logo(sprite.image("musicLogoLeftRu", &light_vars));
    icons.set_logo_dark(sprite.image("musicLogoLeftRu", &dark_vars));
    icons.set_logo_mark(sprite.image("musicLogo", &light_vars));
    icons.set_logo_mark_dark(sprite.image("musicLogo", &dark_vars));
    icons.set_nav_search(get("navigationSearch_xs"));
    icons.set_nav_wave(get("navigationMyVibe_xs"));
    icons.set_nav_trends(get("navigationForYouAndTrends_xs"));
    icons.set_nav_trends_selected(get("navigationForYouAndTrends_selected_xs"));
    icons.set_nav_concerts(get("navigationConcerts_xs"));
    icons.set_nav_concerts_selected(get("navigationConcerts_selected_xs"));
    icons.set_nav_nonmusic(get("navigationNonMusic_xs"));
    icons.set_nav_nonmusic_selected(get("navigationNonMusic_selected_xs"));
    icons.set_nav_collection(get("navigationCollection_xs"));
    icons.set_nav_collection_selected(get("navigationCollection_selected_xs"));
    icons.set_play(get("play_xs"));
    icons.set_pause(get("pause_xs"));
    icons.set_next(get("next_xs"));
    icons.set_prev(get("previous_xs"));
    icons.set_like(get("like_xs"));
    icons.set_liked(get("liked_xs"));
    icons.set_dislike(get("dislike_xs"));
    icons.set_shuffle(get("shuffle_xs"));
    icons.set_repeat(get("repeat_xs"));
    icons.set_repeat_one(get("repeat_one_xs"));
    icons.set_lyrics(get("syncLyrics_xs"));
    icons.set_queue(get("playQueue_xs"));
    icons.set_settings(get("settings_xs"));
    icons.set_volume(get("volume_xs"));
    icons.set_volume_off(get("volumeOff_xs"));
    icons.set_more(get("more_xs"));
    icons.set_search(get("search_xs"));
    icons.set_arrow_left(get("arrowLeft_xs"));
    icons.set_arrow_right(get("arrowRight_xs"));
    icons.set_pin(get("pin_xs"));
    icons.set_trailer(get("trailer_xs"));
    icons.set_explicit(get("explicit_xs"));
    icons.set_plus_badge(get("plus"));
    icons.set_add(get("add_xxs"));
    icons.set_note(get("note_xs"));
    icons.set_more_small(get("more_xxs"));
    icons.set_prev_small(get("previous_xxs"));
    icons.set_next_small(get("next_xxs"));
    icons.set_play_filled(get("play_filled_l"));
    icons.set_pause_filled(get("pause_filled_l"));
    icons.set_play_small(get("play_xxs"));
    icons.set_trailer_small(get("trailer_xxs"));
    icons.set_like_small(get("like_xxs"));
    icons.set_liked_small(get("liked_xxs"));
    icons.set_pin_small(get("pin_xxs"));
    icons.set_pin_filled_small(get("pin_filled_xxs"));
    icons.set_arrow_left_small(get("arrowLeft_xxs"));
    icons.set_arrow_right_small(get("arrowRight_xxs"));
    icons.set_exclamation(get("exclamation_xxxs"));
    icons.set_close_small(get("close_xxs"));
    icons.set_bucket_small(get("bucket_xxs"));
    icons.set_more_xs(get("more_xs"));
    icons.set_play_big(get("play"));
    icons.set_pause_big(get("pause"));
    icons.set_pause_filled_xs(get("pause_filled_xs"));
    icons.set_play_filled_xs(get("play_filled_xs"));
    icons.set_crown(get("crown_xxs"));
    icons.set_chart_up(get("chartUp_xxs"));
    icons.set_chart_down(get("chartDown_xxs"));
    icons.set_chart_new(get("chartNew_xxs"));
    icons.set_chart_same(get("chartSame_xxs"));
    icons.set_add_large(get("add_l"));
    icons.set_pencil(get("pencil_xxs"));
    icons.set_download_small(get("download_xxs"));
    icons.set_fullscreen(get("fullscreen_xs"));
    icons.set_arrow_down(get("arrowDown_xs"));
    icons.set_queue_m(get("playQueue_m"));
    icons.set_lyrics_m(get("syncLyrics_m"));
    icons.set_more_m(get("more_m"));
    icons.set_like_m(get("like_m"));
    icons.set_liked_m(get("liked_m"));
    icons.set_play_m(get("play_m"));
    icons.set_pause_m(get("pause_m"));
    icons.set_repeat_small(get("repeat_xxs"));
    icons.set_repeat_one_small(get("repeat_one_xxs"));
    icons.set_users(get("users_xxxs"));
    icons.set_m_like(get("like_xxs"));
    icons.set_m_liked(get("liked_xxs"));
    icons.set_m_trailer(get("trailer_xxs"));
    icons.set_m_vibe(get("vibe_xxs"));
    icons.set_m_download(get("download_xxs"));
    icons.set_m_play_next(get("playNext_xxs"));
    icons.set_m_play_last(get("playLast_xxs"));
    icons.set_m_dislike(get("dislike_xxs"));
    icons.set_m_add_playlist(get("addToPlaylist_xxs"));
    icons.set_m_lyrics(get("lyrics_xxs"));
    icons.set_m_share(get("share_xxs"));
    icons.set_m_pin(get("pin_xxs"));
    icons.set_m_unpin(get("unpin_xxs"));
    icons.set_m_link(get("link_xxs"));
    icons.set_m_code(get("code_xxs"));
    icons.set_m_album(get("album_xxs"));
    icons.set_m_artist(get("artist_xxs"));
    icons.set_m_info(get("info_xxs"));
    icons.set_m_complain(get("complain_xxs"));
    icons.set_link(get("link_rounded_xxs"));
    icons.set_check(get("check_xxs"));
    icons.set_history_m(get("history_m"));
    icons.set_ruble(get("ruble_xxxs"));
    icons.set_arrow_down_tiny(get("arrowDown_xxxs"));
    icons.set_play_xxs(get("play_xxs"));
    icons.set_play_filled_m(get("play_filled_m"));
    icons.set_like_variant(get("likeVariant_xxs"));
    icons.set_play_filled_xl(get("play_filled_xl"));
    icons.set_edit(get("edit_xxs"));
    icons.set_close_xs(get("close_xs"));
    icons.set_upload(get("upload_xxs"));
}

pub fn run(start_hidden: bool, cfg: Config) -> Result<(), slint::PlatformError> {
    let mut cfg = cfg;
    if !cfg.services_initialized {
        let file = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("services.txt")));
        if let Some(path) = file {
            if cfg.apply_installer_services(&path) {
                cfg.services_initialized = true;
                cfg.save();
                log(format!(
                    "Установщик: сервисы Яндекс={} SoundCloud={} YouTube={} ВКонтакте={}",
                    cfg.service_yandex, cfg.service_soundcloud, cfg.service_youtube, cfg.service_vk
                ));
            }
        }
    }
    if !(cfg.service_yandex || cfg.service_soundcloud || cfg.service_youtube || cfg.service_vk) {
        cfg.service_yandex = true;
        cfg.service_soundcloud = true;
        cfg.service_youtube = true;
        cfg.service_vk = true;
        cfg.save();
    }
    crate::yt::set_connection(&cfg.yt_connection_mode, &cfg.yt_proxy_url);
    let saved_login = cfg.has_saved_login().then(|| cfg.clone());
    let yandex_login_skipped = cfg.yandex_login_skipped;
    crate::api::set_lang(&cfg.lang);
    crate::i18n::set_lang(&cfg.lang);
    let dark = match cfg.theme.as_str() {
        "dark" => true,
        "light" => false,
        _ => !sys::system_light_theme(),
    };
    let assets = load_assets();
    if assets.is_none() {
        log("шрифты и иконки недоступны — нет ни оригинала, ни сети");
    }
    let ui = AppWindow::new()?;
    ui.global::<Theme>().set_macos(cfg!(target_os = "macos"));
    ui.global::<Theme>().set_dark(true);
    let lite = cfg.mode == "lite";
    apply_mode(&ui, lite);
    if let Some(sprite) = &assets {
        set_icons(&ui, sprite);
    }
    load_id_icons(&ui);
    crate::update::ENABLED.store(cfg.check_updates, Ordering::Relaxed);
    start_updates(&ui);

    crate::api::ALLOW_EXPLICIT.store(cfg.allow_explicit, Ordering::Relaxed);
    let player = Player::spawn(notifier());
    player.send(Cmd::Volume(cfg.volume));

    let tracks = Rc::new(TrackRows::new(player.clone()));
    let app = ui.global::<App>();
    app.set_tracks(ModelRc::from(tracks.clone()));
    app.set_version(env!("CARGO_PKG_VERSION").into());
    app.set_app_name(env!("APP_NAME").into());
    app.set_theme_mode(cfg.theme.clone().into());
    app.set_lang(cfg.lang.clone().into());
    ui.global::<T>().set_lang(cfg.lang.clone().into());
    ui.global::<T>().on_tr(|s: SharedString| SharedString::from(crate::i18n::tr(s.as_str())));
    app.set_nav_collapsed(cfg.navbar_collapsed);
    app.set_station_name(cfg.station_name.clone().into());
    app.set_service_yandex_enabled(cfg.service_yandex);
    app.set_service_soundcloud_enabled(cfg.service_soundcloud);
    app.set_service_youtube_enabled(cfg.service_youtube);
    app.set_service_vk_enabled(cfg.service_vk);
    app.set_yt_connection_mode(cfg.yt_connection_mode.clone().into());
    app.set_yt_proxy_url(cfg.yt_proxy_url.clone().into());
    app.set_yt_tools_installed(crate::tools::installed());
    app.set_logged_out(true);
    app.set_restoring_login(saved_login.is_some());
    app.set_login_chooser(false);

    let discord = crate::discord::Discord::spawn(
        player.clone(),
        crate::discord::DiscordCfg { enabled: cfg.discord_enabled, app_id: cfg.discord_app_id.clone() },
    );
    app.set_discord_on(cfg.discord_enabled);
    app.set_autostart(sys::autostart_enabled());
    app.set_check_updates(cfg.check_updates);
    app.set_updates_available(crate::update::AVAILABLE);
    app.set_project_repository(crate::update::REPOSITORY.into());
    app.set_allow_explicit(cfg.allow_explicit);
    show_playback_rules(&app, &cfg.playback_rules);
    player.send(Cmd::Rules(cfg.playback_rules.clone()));
    app.set_crossfade(cfg.crossfade);
    app.set_advanced_automix(cfg.advanced_automix);
    crate::crossfade::models::set_enabled(cfg.crossfade && cfg.advanced_automix);
    crate::anticensor::set_enabled(cfg.anticensor);
    app.set_anticensor(cfg.anticensor);
    player.send(Cmd::Anticensor(cfg.anticensor));
    app.set_crossfade_seconds(cfg.crossfade_seconds.clamp(1, 24) as i32);
    player.send(Cmd::Crossfade(if cfg.crossfade { cfg.crossfade_seconds.clamp(1, 24) } else { 0 }));
    app.set_windows(cfg!(windows));
    app.set_macos(cfg!(target_os = "macos"));
    app.set_translations(crate::i18n::available());
    app.set_download_dir(music_dir(&cfg).display().to_string().into());
    app.set_download_flac(cfg.download_flac);
    app.set_hidden_blocks(landing_ui::hidden_titles(&cfg).into());
    let places = Rc::new(Places::default());
    places.mini.set(cfg.mini_pos.map(|[x, y]| slint::PhysicalPosition::new(x, y)));
    if let Some([w, h]) = cfg.window_size {
        let size = slint::PhysicalSize::new(w, h);
        places.restored.set(Some(size));
        ui.window().set_size(size);
    }
    if let Some([x, y]) = cfg.window_pos {
        ui.window().set_position(slint::PhysicalPosition::new(x, y));
    }
    if cfg.window_maximized {
        ui.window().set_maximized(true);
        app.set_maximized(true);
    }
    let ctx = Rc::new(Ctx {
        ui: ui.as_weak(),
        lite: Cell::new(lite),
        player: player.clone(),
        discord,
        images: Images::new(lite),
        lyric_tick: Timer::default(),
        volume_save: Timer::default(),
        eq_save: Timer::default(),
        #[cfg(any(windows, target_os = "macos"))]
        wave_visual: wave_visual::WaveVisual::attach(&ui, player.eq.spectrum.clone()),
        #[cfg(target_os = "macos")]
        window_occluded: Cell::new(false),
        tracks,
        st: RefCell::new(State {
            cfg,
            dark,
            uid: String::new(),
            started: false,
            wheel: Vec::new(),
            liked_albums: Default::default(),
            liked_playlists: Default::default(),
            grid_key: None,
            grid_titles: HashMap::new(),
            grid: Vec::new(),
            grid_tab: 0,
            net: None,
            pins: Vec::new(),
            playlists: Vec::new(),
            albums: Vec::new(),
            coll_shown: None,
            pl_tab: 0,
            album_tab: 0,
            list_key: None,
            list_shown: None,
            focus_track: None,
            history: Vec::new(),
            forward: Vec::new(),
            track_id: None,
            wave_art_track: None,
            wave_words_for: None,
            wave_filters: WaveFilters::default(),
            wave_filter_request: 0,
            wave_filters_applying: false,
            wave_rooms: Vec::new(),
            wave_room_request: 0,
            toast_timer: None,
            cards: HashMap::new(),
            search_shown: None,
            search_suggestions_shown: None,
            results_key: None,
            results_shown: None,
            results: Vec::new(),
            search_timer: None,
            quick: Default::default(),
            chart: Vec::new(),
            artist_key: None,
            artist_shown: None,
            artist_tracks: Vec::new(),
            liked_artists: Default::default(),
            menu_track: None,
            rename_key: None,
            menu_playlists: Vec::new(),
            lyrics_for: None,
            lyrics_track: None,
            lyrics: Vec::new(),
            lyrics_static: false,
            sc_query: String::new(),
            sc_tracks: Vec::new(),
            sc_playlists: Vec::new(),
            sc_artists: Vec::new(),
            sc_list_tracks: Vec::new(),
            sc_list_all: Vec::new(),
            sc_gen: 0,
            sc_retry: None,
            sc_timer: None,
            sc_artist_id: None,
            sc_playlist_id: None,
            lyric_target: -1,
            lyrics_wheel_timer: None,
            lyrics_mouse_timer: None,
            fs_controls_timer: None,
            queue_snapshot: None,
            pending_list: None,
            likes_revision: 0,
            library_revision: 0,
            pending_entities: Default::default(),
            entity_changes: HashMap::new(),
            blob_src: None,
            blob_requested: false,
            vibe_key: None,
            trailer: None,
            downloading: false,
            station: None,
            station_found: Vec::new(),
            station_resume: None,
            station_cover_id: None,
            station_track: None,
        }),
    });
    CTX.with(|c| *c.borrow_mut() = Some(ctx.clone()));

    let p = player.clone();
    app.on_play_pause(move || {
        // Пульт Станции активен: play/pause уходит на колонку, локальный плеер не трогаем.
        let station = CTX.with(|c| c.borrow().as_ref().and_then(|c| c.st.borrow().station.clone()));
        if let Some(r) = station {
            let cmd = if r.state().playing { crate::station::RemoteCmd::Pause } else { crate::station::RemoteCmd::Play };
            r.send(cmd);
            return;
        }
        let started = CTX.with(|c| c.borrow().as_ref().map(|c| c.st.borrow().started)).unwrap_or(true);
        if started {
            p.send(Cmd::PlayPause);
        } else {
            with_ctx(|c| c.start());
        }
    });
    let p = player.clone();
    app.on_next(move || {
        let sent = CTX.with(|c| c.borrow().as_ref().is_some_and(|c| c.station_send(crate::station::RemoteCmd::Next)));
        if !sent {
            p.send(Cmd::Next);
        }
    });
    let p = player.clone();
    app.on_prev(move || {
        let sent = CTX.with(|c| c.borrow().as_ref().is_some_and(|c| c.station_send(crate::station::RemoteCmd::Prev)));
        if !sent {
            p.send(Cmd::Prev);
        }
    });
    let p = player.clone();
    app.on_seek(move |s| {
        let sent = CTX.with(|c| c.borrow().as_ref().is_some_and(|c| c.station_send(crate::station::RemoteCmd::Seek(s))));
        if !sent {
            p.send(Cmd::Seek(s));
        }
    });
    let p = player.clone();
    app.on_like(move || {
        if let Some(t) = p.state().track {
            with_ctx(|c| c.like(t));
        }
    });
    let p = player.clone();
    app.on_dislike(move || p.send(Cmd::Dislike));
    let p = player.clone();
    app.on_cycle_repeat(move || {
        let next = match p.state().repeat {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        };
        p.send(Cmd::Repeat(next));
    });
    let p = player.clone();
    app.on_toggle_shuffle(move || p.send(Cmd::Shuffle(!p.state().shuffle)));
    app.on_set_volume(|volume| {
        if !volume.is_finite() {
            return;
        }
        with_ctx(|ctx| {
            let volume = volume.clamp(0.0, 1.0);
            // Пульт Станции активен: громкость колонки, локальная громкость не меняется.
            if ctx.station_send(crate::station::RemoteCmd::Volume(volume)) {
                ctx.ui().global::<App>().set_volume(volume);
                return;
            }
            if ctx.st.borrow().cfg.volume == volume {
                return;
            }
            ctx.st.borrow_mut().cfg.volume = volume;
            ctx.ui().global::<App>().set_volume(volume);
            ctx.player.send(Cmd::Volume(volume));
            ctx.volume_save.start(TimerMode::SingleShot, Duration::from_millis(250), || {
                with_ctx(|ctx| ctx.st.borrow().cfg.save());
            });
        });
    });
    app.on_format_time(|s| mmss(s).into());

    app.on_navigate(|page| with_ctx(|c| c.navigate(page, None, true)));
    app.on_open_pin(|i| with_ctx(|c| c.open_pin(i as usize)));
    app.on_open_likes(|| with_ctx(|c| c.navigate(Page::List, Some("likes".into()), true)));
    app.on_open_playlist(|i| {
        with_ctx(|c| {
            let p = c.st.borrow().playlists.get(i as usize).cloned();
            if let Some(p) = p {
                c.navigate(Page::List, Some(format!("playlist:{}:{}", p.uid, p.kind)), true);
            }
        })
    });
    app.on_open_album(|i| {
        with_ctx(|c| {
            let a = c.st.borrow().albums.get(i as usize).cloned();
            if let Some(a) = a {
                c.navigate(Page::List, Some(format!("album:{}", a.id)), true);
            }
        })
    });
    app.on_open_top_artist(|i| {
        with_ctx(|c| {
            let Some(data) = c.collection() else { return };
            let Data::Collection(col) = &*data else { return };
            let Some(a) = col.top_artists.get(i as usize) else { return };
            c.navigate(Page::Artist, Some(format!("artist:{}", a.artist.id)), true);
        })
    });
    app.on_select_playlist_tab(|i| {
        with_ctx(|c| {
            c.st.borrow_mut().pl_tab = i.max(0) as usize;
            c.show_playlist_tab();
        })
    });
    app.on_select_album_tab(|i| {
        with_ctx(|c| {
            c.st.borrow_mut().album_tab = i.max(0) as usize;
            c.show_album_tab();
        })
    });
    app.on_create_playlist(|| {
        with_ctx(|c| {
            let Some(net) = c.st.borrow().net.clone() else { return };
            let title = crate::i18n::tr("Новый плейлист");
            crate::net::background(move || match net.api.create_playlist(&net.uid, &title) {
                Ok(pl) => {
                    net.refresh("playlists");
                    net.refresh("collection");
                    let key = format!("playlist:{}:{}", pl.uid, pl.kind);
                    let _ = slint::invoke_from_event_loop(move || {
                        with_ctx(|c| {
                            if !c.current_session(&net) { return; }
                            c.st.borrow_mut().rename_key = Some(key.clone());
                            c.navigate(Page::List, Some(key), true);
                        })
                    });
                }
                Err(e) => net.say(format!("{}: {e}", crate::i18n::tr("Не удалось создать плейлист"))),
            });
        })
    });
    app.on_play_likes_preview(|i| {
        with_ctx(|c| {
            let Some(data) = c.collection() else { return };
            let Data::Collection(col) = &*data else { return };
            let Some(t) = col.likes_preview.get(i as usize).cloned() else { return };
            let ui = c.ui();
            let app = ui.global::<App>();
            if app.get_has_track() && app.get_track_id().as_str() == t.id {
                if !c.station_toggle() {
                    c.player.send(Cmd::PlayPause);
                }
                return;
            }
            c.request_list("likes".into(), Some(t.id));
        })
    });
    app.on_like_preview(|i| {
        with_ctx(|c| {
            let Some(data) = c.collection() else { return };
            let Data::Collection(col) = &*data else { return };
            if let Some(t) = col.likes_preview.get(i as usize).cloned() {
                c.like(t);
            }
        })
    });
    app.on_play_wheel(|i| with_ctx(|c| c.play_wheel(i as usize)));
    app.on_go_back(|| with_ctx(|c| c.go_back()));
    app.on_go_forward(|| with_ctx(|c| c.go_forward()));
    app.on_play_list(|i| with_ctx(|c| c.play_list(i)));
    app.on_like_track(|i| {
        with_ctx(|c| {
            let Some(t) = c.view_track(i as usize) else { return };
            c.like(t);
        })
    });
    app.on_request_cover(|i| with_ctx(|c| c.request_cover(i as usize)));
    app.on_filter_changed(|_| with_ctx(|c| c.apply_filter()));

    register_extra(&app);
    sc_ui::register(&app);
    yt_video::register(&app);
    let start_cfg = ctx.st.borrow().cfg.clone();
    let last_svc = crate::sc::last_service();
    let start_svc = if start_cfg.service_enabled(last_svc) {
        last_svc.clamp(0, 3)
    } else if start_cfg.service_soundcloud {
        1
    } else if start_cfg.service_youtube {
        2
    } else if start_cfg.service_vk {
        3
    } else {
        0
    };
    // Последняя страница сервиса из прошлой сессии (если она этому сервису подходит).
    let saved_route = start_cfg.last_routes.get(start_svc as usize).cloned().unwrap_or_default();
    let restore = |svc: i32| Ctx::parse_route(&saved_route).filter(|(p, k)| Ctx::route_belongs(svc, *p, k.as_deref()));
    if start_svc == 1 {
        app.set_service(1);
        with_ctx(|c| c.sc_refresh_account());
        match restore(1) {
            Some((page, key)) => with_ctx(|c| c.navigate(page, key, false)),
            None => app.set_page(Page::ScHome),
        }
    } else if start_svc == 2 {
        app.set_service(2);
        with_ctx(|c| c.sc_refresh_account());
        match restore(2) {
            Some((page, key)) => with_ctx(|c| c.navigate(page, key, false)),
            None => {
                app.set_page(Page::ScPlaylists);
                with_ctx(|c| c.sc_load_playlists());
            }
        }
    } else if start_svc == 3 {
        app.set_service(3);
        with_ctx(|c| c.sc_refresh_account());
        match restore(3) {
            Some((page, key)) => with_ctx(|c| c.navigate(page, key, false)),
            None => {
                app.set_page(Page::ScPlaylists);
                with_ctx(|c| c.sc_load_playlists());
            }
        }
    } else if let Some((page, key)) = restore(0) {
        with_ctx(|c| c.navigate(page, key, false));
    }
    multivibe::register(&app);
    landing_ui::register(&app);
    history_ui::register(&app);
    landing_ui::load_concert_assets(&app);

    let weak = ui.as_weak();
    app.on_drag_window(move || {
        if let Some(ui) = weak.upgrade() {
            #[cfg(windows)]
            {
                sys::drag_window(&ui.window());
                release_after_windows_drag(&ui);
            }
            #[cfg(not(windows))]
            {
                ui.window().with_winit_window(|w| {
                    let _ = w.drag_window();
                });
                release_after_system_drag(&ui);
            }
        }
    });
    let weak = ui.as_weak();
    let pl = places.clone();
    app.on_toggle_mini(move || {
        use winit::dpi::LogicalSize;
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        let w = ui.window();
        if !app.get_mini() {
            let was_max = w.is_maximized();
            pl.normal.set(Some((window_pos(w), w.size(), was_max)));
            app.set_mini(true);
            app.set_maximized(false);
            let mini_size = slint::LogicalSize::new(420.0, 120.0);
            // KWin в ответ на set_maximized(false) присылает текущий размер и перебивает размер плашки.
            if was_max {
                w.set_maximized(false);
            }
            // Slint обновит ограничения размера только на следующем кадре, а Windows без этого не даст ужать окно.
            w.with_winit_window(|ww| {
                if was_max {
                    ww.set_maximized(false);
                }
                ww.set_min_inner_size(Some(LogicalSize::new(320.0, mini_size.height)));
            });
            let k = w.scale_factor();
            let (mw, mh, gap) = ((mini_size.width * k) as i32, (mini_size.height * k) as i32, (16.0 * k) as i32);
            let (l, t, r, b) = sys::work_area(w);
            let position = pl.mini.get().unwrap_or(slint::PhysicalPosition::new(r - mw - gap, b - mh - gap));
            let position = slint::PhysicalPosition::new(position.x.min(r - mw).max(l), position.y.min(b - mh).max(t));
            #[cfg(target_os = "macos")]
            let animated = !was_max && app.get_motion() && sys::animate_window_frame(w, mini_size, Some(position));
            #[cfg(not(target_os = "macos"))]
            let animated = false;
            if !animated {
                w.set_size(mini_size);
                w.set_position(position);
            }
            // Композитор на Linux возвращает размер развёрнутого окна уже после нашего запроса.
            #[cfg(target_os = "linux")]
            {
                let weak = weak.clone();
                Timer::single_shot(Duration::from_millis(150), move || {
                    let Some(ui) = weak.upgrade() else { return };
                    let w = ui.window();
                    if ui.global::<App>().get_mini() && w.size().height as f32 > (mini_size.height + 32.0) * w.scale_factor() {
                        w.set_size(mini_size);
                    }
                });
            }
        } else {
            pl.mini.set(window_pos(w).or(pl.mini.get()));
            let normal = pl.normal.take();
            #[cfg(target_os = "macos")]
            let animated = app.get_motion() && normal.is_some_and(|(position, size, max)| {
                !max && sys::animate_window_frame(w, size.to_logical(w.scale_factor()), position)
            });
            #[cfg(not(target_os = "macos"))]
            let animated = false;
            app.set_mini(false);
            w.with_winit_window(|ww| ww.set_min_inner_size(Some(LogicalSize::new(800.0, 600.0))));
            match normal {
                Some((pos, size, max)) => {
                    if !animated {
                        w.set_size(if max { pl.restored.get().unwrap_or(size) } else { size });
                    }
                    if let Some(pos) = pos.filter(|_| !animated) {
                        w.set_position(pos);
                        // Оконный менеджер X11 может сдвинуть окно, пока применяет новый размер.
                        #[cfg(target_os = "linux")]
                        {
                            let weak = weak.clone();
                            Timer::single_shot(Duration::from_millis(150), move || {
                                let Some(ui) = weak.upgrade() else { return };
                                if !ui.global::<App>().get_mini() && window_pos(ui.window()) != Some(pos) {
                                    ui.window().set_position(pos);
                                }
                            });
                        }
                    }
                    if max {
                        w.set_maximized(true);
                        app.set_maximized(true);
                    }
                }
                None => w.set_size(slint::LogicalSize::new(1280.0, 800.0)),
            }
        }
        #[cfg(target_os = "macos")]
        {
            let weak = ui.as_weak();
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(ui) = weak.upgrade() {
                    rescale(&ui, true);
                    ui.window().request_redraw();
                }
            });
        }
    });
    let weak = ui.as_weak();
    app.on_resize_window(move |dir| {
        use winit::window::ResizeDirection as D;
        let d = [D::North, D::NorthEast, D::East, D::SouthEast, D::South, D::SouthWest, D::West, D::NorthWest][dir.clamp(0, 7) as usize];
        if let Some(ui) = weak.upgrade() {
            ui.window().with_winit_window(|w| {
                let _ = w.drag_resize_window(d);
            });
            release_after_system_drag(&ui);
        }
    });
    let weak = ui.as_weak();
    app.on_toggle_maximize(move || {
        if let Some(ui) = weak.upgrade() {
            let m = !ui.window().is_maximized();
            ui.window().set_maximized(m);
            ui.global::<App>().set_maximized(m);
        }
    });
    let weak = ui.as_weak();
    app.on_minimize(move || {
        if let Some(ui) = weak.upgrade() {
            ui.window().set_minimized(true);
        }
    });
    // Как у оригинала на Windows: пока играет трек, окно прячется в трей, иначе приложение закрывается.
    // На Linux трея пока нет, там закрытие всегда выход.
    #[cfg(windows)]
    let media = {
        let weak = ui.as_weak();
        let p = player.clone();
        app.on_close(move || {
            if p.state().playing {
                if let Some(ui) = weak.upgrade() {
                    if sys::created(ui.window()) {
                        sys::hide(ui.window());
                        sys::trim_memory();
                        return;
                    }
                }
            }
            quit();
        });
        let hwnd = install_tray(&ui, &player);
        let media = hwnd.and_then(|hwnd| crate::media::install(&ui, &player, Some(hwnd)));
        if media.is_none() {
            crate::tray::register_media_keys();
        }
        media
    };
    #[cfg(not(windows))]
    {
        app.on_close(quit);
        let weak = ui.as_weak();
        sys::on_wake(move || {
            let _ = weak.upgrade_in_event_loop(|ui| reveal(&ui));
        });
        #[cfg(target_os = "linux")]
        install_mpris(&ui, &player);
    }

    #[cfg(target_os = "macos")]
    let media = crate::media::install(&ui, &player, None);
    #[cfg(target_os = "macos")]
    {
        let player = player.clone();
        let weak = ui.as_weak();
        ui.window().on_close_requested(move || {
            if let Some(ui) = weak.upgrade().filter(|_| player.state().playing) {
                ui.window().set_minimized(true);
            } else {
                quit();
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
    }

    let key_modifiers = Cell::new(winit::keyboard::ModifiersState::empty());
    ui.window().on_winit_window_event(move |_w, ev| {
        use slint::winit_030::EventResult;
        use winit::event::{ElementState, MouseButton, WindowEvent};
        match ev {
            WindowEvent::ModifiersChanged(modifiers) => {
                key_modifiers.set(modifiers.state());
                EventResult::Propagate
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let mut handled = false;
                with_ctx(|c| handled = c.quick_key(event.physical_key, event.repeat, key_modifiers.get()));
                if handled { EventResult::PreventDefault } else { EventResult::Propagate }
            }
            #[cfg(target_os = "macos")]
            WindowEvent::Occluded(occluded) => {
                with_ctx(|c| c.window_occluded.set(*occluded));
                EventResult::Propagate
            }
            WindowEvent::CursorMoved { position, .. } => {
                let p = position.to_logical::<f32>(_w.scale_factor() as f64);
                LAST_CURSOR.set(slint::LogicalPosition::new(p.x, p.y));
                EventResult::Propagate
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Back, .. } => {
                with_ctx(|c| c.go_back());
                EventResult::PreventDefault
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Forward, .. } => {
                with_ctx(|c| c.go_forward());
                EventResult::PreventDefault
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                after_dpi_change();
                EventResult::Propagate
            }
            WindowEvent::Moved(_) => {
                after_move();
                EventResult::Propagate
            }
            _ => EventResult::Propagate,
        }
    });

    let tick = Timer::default();
    tick.start(TimerMode::Repeated, Duration::from_millis(250), || with_ctx(|c| c.sync_player()));

    // «Как в системе» следит за темой Windows и на ходу. На Linux её отдаёт портал через
    // gdbus, запускать его каждые пару секунд не стоит.
    #[cfg(any(windows, target_os = "macos"))]
    let theme_tick = Timer::default();
    #[cfg(any(windows, target_os = "macos"))]
    theme_tick.start(TimerMode::Repeated, Duration::from_secs(2), || {
        with_ctx(|c| {
            if c.st.borrow().cfg.theme != "system" {
                return;
            }
            let dark = !sys::system_light_theme();
            if c.st.borrow().dark == dark {
                return;
            }
            c.st.borrow_mut().dark = dark;
            let ui = c.ui();
            ui.global::<Theme>().set_dark(ui.global::<App>().get_page() == Page::Wave || dark || ui.global::<App>().get_service() != 0);
        })
    });

    let weak = ui.as_weak();
    let pl = places.clone();
    app.on_window_resized(move || {
        let weak = weak.clone();
        let pl = pl.clone();
        Timer::single_shot(Duration::ZERO, move || {
            if let Some(ui) = weak.upgrade() {
                apply_ui_scale(&ui);
                let w = ui.window();
                if !w.is_maximized() && !w.is_minimized() && !ui.global::<App>().get_mini() {
                    pl.restored.set(Some(w.size()));
                }
            }
        });
    });

    if !start_hidden {
        reveal(&ui);
    }
    if start_svc != 0 {
        // Открыт SoundCloud/YouTube Music — экран входа в Яндекс не нужен.
        app.set_logged_out(false);
    } else if let Some(cfg) = saved_login {
        Timer::single_shot(Duration::ZERO, move || restore_login(cfg));
    } else if yandex_login_skipped && matches!(last_svc, 1 | 2 | 3) {
        // Вход в Яндекс пропущен ранее — сразу открываем выбранный сервис без экрана входа.
        app.set_logged_out(false);
    } else {
        ctx.show_login_chooser();
    }
    slint::run_event_loop_until_quit()?;
    if ctx.volume_save.running() || ctx.eq_save.running() {
        ctx.st.borrow().cfg.save();
    }
    save_places(&ui, &places);
    #[cfg(any(windows, target_os = "macos"))]
    drop(media);
    sys::cleanup();
    // Фоновые потоки (аудио, сеть, обложки) не ждём: иначе процесс может остаться
    // без окна и держать мьютекс, и следующий запуск молча закроется.
    std::process::exit(0)
}

fn restore_login(mut cfg: Config) {
    std::thread::spawn(move || {
        let storage = cfg.resolve_login();
        let (renewed, account) = crate::auth::restore_account(&mut cfg);
        #[cfg(target_os = "macos")]
        if matches!(storage, LoginStorage::Unavailable) && matches!(account, Err(AccountError::Unauthorized)) {
            let _ = slint::invoke_from_event_loop(|| {
                with_ctx(|ctx| ctx.show_login_error("Не удалось открыть файл сеанса. Проверьте права доступа и нажмите «Повторить».", true));
            });
            return;
        }
        let sealed = match (renewed, storage) {
            _ if matches!(account, Err(AccountError::Forbidden | AccountError::Unauthorized)) => None,
            (true, _) => Some(cfg.seal_credentials()),
            #[cfg(not(target_os = "macos"))]
            (_, LoginStorage::NeedsSealing) => Some(cfg.seal_credentials()),
            _ => None,
        };
        let _ = slint::invoke_from_event_loop(move || {
            with_ctx(|ctx| ctx.finish_login(cfg, sealed, account));
        });
    });
}

/// Медиаклавиши и плеер в панели Linux. Команды выполняются так же, как кнопки в окне.
#[cfg(target_os = "linux")]
fn install_mpris(ui: &AppWindow, player: &Player) {
    let weak = ui.as_weak();
    let p = player.clone();
    crate::mpris::spawn(player.clone(), move |e| {
        let p = p.clone();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            use crate::mpris::Event;
            let app = ui.global::<App>();
            let s = p.state();
            match e {
                Event::PlayPause => app.invoke_play_pause(),
                Event::Play if !s.playing => app.invoke_play_pause(),
                Event::Pause if s.playing => app.invoke_play_pause(),
                Event::Play | Event::Pause => {}
                Event::Next => p.send(Cmd::Next),
                Event::Prev => p.send(Cmd::Prev),
                Event::Seek(sec) => p.send(Cmd::Seek(sec)),
                Event::SeekBy(sec) => p.send(Cmd::Seek((s.position + sec).max(0.0))),
                Event::Volume(v) => app.invoke_set_volume(v),
                Event::Raise => reveal(&ui),
                Event::Quit => quit(),
            }
        });
    });
}

#[cfg(windows)]
fn install_tray(ui: &AppWindow, player: &Player) -> Option<*mut std::ffi::c_void> {
    let weak = ui.as_weak();
    let p = player.clone();
    crate::tray::install(
        move |e| {
            use crate::tray::Event;
            let Some(ui) = weak.upgrade() else { return };
            match e {
                Event::Toggle => {
                    if !sys::is_shown(ui.window()) {
                        reveal(&ui);
                    } else if sys::is_minimized(ui.window()) {
                        sys::raise(ui.window());
                    } else {
                        ui.window().set_minimized(true);
                    }
                }
                Event::Show => reveal(&ui),
                Event::PlayPause => ui.global::<App>().invoke_play_pause(),
                Event::Prev => p.send(Cmd::Prev),
                Event::Next => p.send(Cmd::Next),
                Event::Updates => sys::open_url(concat!(env!("CARGO_PKG_REPOSITORY"), "/releases")),
                Event::Terms => sys::open_url("https://yandex.ru/legal/music_mobile_agreement/"),
                Event::Recommendations => sys::open_url("https://music.yandex.ru/legal/recommendations/ru/#music"),
                Event::Support => sys::open_url(SUPPORT_CHAT),
                Event::Quit => quit(),
            }
        },
        {
            let weak = ui.as_weak();
            let p = player.clone();
            move || {
                let minimized = weak.upgrade().is_none_or(|ui| !sys::is_shown(ui.window()) || sys::is_minimized(ui.window()));
                let s = p.state();
                crate::tray::MenuState {
                    minimized,
                    playing: s.playing,
                    can_prev: s.track.is_some(),
                    can_next: s.track.is_some(),
                }
            }
        },
    )
}

// ---------- цвета волны и плеера ----------

fn hsl(c: [u8; 3]) -> (f32, f32, f32) {
    let (r, g, b) = (c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    if max == min {
        return (0.0, 0.0, l * 100.0);
    }
    let d = max - min;
    let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    } * 60.0;
    (h.round(), (s * 100.0).round(), (l * 100.0).round())
}

fn from_hsl(h: f32, s: f32, l: f32) -> Color {
    let (s, l) = (s / 100.0, l / 100.0);
    let k = |n: f32| (n + h / 30.0) % 12.0;
    let a = s * l.min(1.0 - l);
    let f = |n: f32| l - a * (-1.0f32).max((k(n) - 3.0).min(9.0 - k(n)).min(1.0));
    Color::from_rgb_u8((f(0.0) * 255.0).round() as u8, (f(8.0) * 255.0).round() as u8, (f(4.0) * 255.0).round() as u8)
}

/// Фон плеера оригинала: тот же оттенок и насыщенность, светлота 20%.
fn player_tint(c: [u8; 3]) -> Color {
    let (h, s, _) = hsl(c);
    from_hsl(h, s, 20.0)
}

/// Корзина палитры «Моей волны» для цвета трека — как getVibePaletteColors.
fn vibe_bucket(c: Option<[u8; 3]>) -> &'static (&'static str, u16, u16, [u8; 3], [[u8; 3]; 16]) {
    use crate::palette::{BUCKETS, LIGHTNESS};
    let by_name = |n: &str| BUCKETS.iter().find(|b| b.0 == n);
    let fallback = by_name("slate").expect("slate");
    let Some(c) = c else { return fallback };
    let (h, s, l) = hsl(c);
    let found = if s > 0.0 {
        let h = h as u16;
        BUCKETS.iter().find(|b| if b.1 > b.2 { h >= b.1 || h <= b.2 } else { h >= b.1 && h <= b.2 })
    } else {
        let l = l as u8;
        let last = LIGHTNESS.len() - 1;
        LIGHTNESS
            .iter()
            .enumerate()
            .find(|(i, b)| if *i == last { l >= b.1 && l <= b.2 } else { l >= b.1 && l < b.2 })
            .and_then(|(_, b)| by_name(b.0))
    };
    found.unwrap_or(fallback)
}

/// Режим наложения luminosity: оттенок фона, яркость картинки.
fn recolor(src: &SharedPixelBuffer<Rgba8Pixel>, c: [u8; 3]) -> Image {
    let lum = |r: f32, g: f32, b: f32| 0.3 * r + 0.59 * g + 0.11 * b;
    let (cr, cg, cb) = (c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0);
    let cl = lum(cr, cg, cb);
    let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(src.width(), src.height());
    for (o, p) in out.make_mut_slice().iter_mut().zip(src.as_slice()) {
        let l = lum(p.r as f32 / 255.0, p.g as f32 / 255.0, p.b as f32 / 255.0);
        let d = l - cl;
        let (mut r, mut g, mut b) = (cr + d, cg + d, cb + d);
        let ll = lum(r, g, b);
        let n = r.min(g).min(b);
        let x = r.max(g).max(b);
        if n < 0.0 {
            r = ll + (r - ll) * ll / (ll - n);
            g = ll + (g - ll) * ll / (ll - n);
            b = ll + (b - ll) * ll / (ll - n);
        }
        if x > 1.0 {
            r = ll + (r - ll) * (1.0 - ll) / (x - ll);
            g = ll + (g - ll) * (1.0 - ll) / (x - ll);
            b = ll + (b - ll) * (1.0 - ll) / (x - ll);
        }
        *o = Rgba8Pixel { r: (r * 255.0) as u8, g: (g * 255.0) as u8, b: (b * 255.0) as u8, a: p.a };
    }
    Image::from_rgba8(out)
}

fn fade_bottom(image: &Image) -> Image {
    let Some(mut buffer) = image.to_rgba8() else { return image.clone() };
    let (width, height) = (buffer.width() as usize, buffer.height() as usize);
    let pixels = buffer.make_mut_slice();
    for y in height * 6 / 10..height {
        let opacity = ((0.92 - y as f32 / height as f32) / 0.32).clamp(0.0, 1.0);
        let opacity = opacity * opacity * (3.0 - 2.0 * opacity);
        for pixel in &mut pixels[y * width..(y + 1) * width] {
            pixel.a = (f32::from(pixel.a) * opacity) as u8;
        }
    }
    Image::from_rgba8(buffer)
}

fn wave_fact_backdrop(window: &slint::Window) -> Option<Image> {
    let frame = window.take_snapshot().ok()?;
    let (width, height) = (frame.width(), frame.height());
    if width == 0 || height == 0 {
        return None;
    }
    let source = image::RgbaImage::from_raw(width, height, frame.as_bytes().to_vec())?;
    let scale = (640.0 / width.max(height) as f32).min(1.0);
    let scaled = image::imageops::resize(&source, (width as f32 * scale).round().max(1.0) as u32,
        (height as f32 * scale).round().max(1.0) as u32, image::imageops::FilterType::Triangle);
    let filtered = image::imageops::blur(&scaled, 20.0 * window.scale_factor() * scale);
    Some(Image::from_rgba8(SharedPixelBuffer::clone_from_slice(filtered.as_raw(), filtered.width(), filtered.height())))
}

const BLOB_URL: &str = "https://avatars.mds.yandex.net/get-music-misc/2419084/img.69c4e2a11982013a65e2121b/400x400";

fn card_from_artist(a: &crate::api::Artist) -> Card {
    Card {
        title: a.name.clone(),
        subtitle: String::new(),
        year: String::new(),
        likes: None,
        covers: a.cover.iter().cloned().collect(),
        round: true,
        explicit: false,
        target: format!("artist:{}", a.id),
    }
}

fn card_from_album(a: &Album) -> Card {
    Card {
        title: a.title.clone(),
        subtitle: a.artists.clone(),
        year: a.year.map(|y| y.to_string()).unwrap_or_default(),
        likes: None,
        covers: a.cover.iter().cloned().collect(),
        round: false,
        explicit: false,
        target: format!("album:{}", a.id),
    }
}

fn card_from_playlist(p: &Playlist) -> Card {
    Card {
        title: p.title.clone(),
        subtitle: p.owner.clone(),
        year: String::new(),
        likes: None,
        covers: p.covers.clone(),
        round: false,
        explicit: false,
        target: format!("playlist:{}:{}", p.uid, p.kind),
    }
}

fn track_link(t: &Track) -> String {
    match &t.album_id {
        Some(a) => format!("https://music.yandex.ru/album/{a}/track/{}", t.id),
        None => format!("https://music.yandex.ru/track/{}", t.id),
    }
}

/// Код для вставки плеера на сайт, как в окне «HTML-код» оригинала.
fn iframe_code(path: &str, w: u32, h: u32, link: &str) -> String {
    format!(
        "<iframe frameborder=\"0\" allow=\"clipboard-write\" style=\"border:none;width:{w}px;height:{h}px;\" width=\"{w}\" height=\"{h}\" src=\"https://music.yandex.ru/iframe/{path}\">Слушайте {link} на Яндекс Музыке</iframe>"
    )
}

/// Имя файла или папки, которое Windows точно примет: без запрещённых и управляющих
/// символов, без точки и пробела в конце, не зарезервированное (CON, NUL, COM1…), не длиннее `max`.
fn file_name_max(s: &str, max: usize) -> String {
    let mut out: String = s
        .chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) || (c as u32) < 0x20 { '_' } else { c })
        .collect();
    if out.chars().count() > max {
        out = out.chars().take(max).collect();
    }
    let out = out.trim_end_matches(['.', ' ']).trim_start().to_string();
    if out.is_empty() {
        return "_".into();
    }
    let stem = out.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        format!("_{out}")
    } else {
        out
    }
}

fn file_name(s: &str) -> String {
    file_name_max(s, 100)
}

impl Ctx {
    // ---------- вход ----------

    fn login_start(self: &Rc<Self>) {
        static GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let gen = GEN.fetch_add(1, Ordering::SeqCst) + 1;
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_logged_out(true);
        app.set_login_chooser(false);
        app.set_collection_color(Color::default());
        app.set_restoring_login(false);
        app.set_login_retry(false);
        app.set_login_code(SharedString::new());
        app.set_login_error(SharedString::new());
        let mut cfg = self.st.borrow().cfg.clone();
        let weak = self.ui.clone();
        std::thread::spawn(move || {
            let alive = || GEN.load(Ordering::SeqCst) == gen;
            let set = move |code: String, err: String| {
                let w = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = w.upgrade() {
                        let app = ui.global::<App>();
                        app.set_login_code(code.into());
                        app.set_login_error(err.into());
                    }
                });
            };
            let dc = match crate::auth::device_code() {
                Ok(dc) => dc,
                Err(e) => return set(String::new(), format!("Не удалось получить код: {e}")),
            };
            set(dc.user_code.clone(), String::new());
            let deadline = Instant::now() + Duration::from_secs(dc.expires_in);
            while alive() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_secs(dc.interval));
                if !alive() {
                    return;
                }
                match crate::auth::poll(&dc.device_code) {
                    crate::auth::Poll::Pending => continue,
                    crate::auth::Poll::Failed(e) => return set(String::new(), format!("Вход не удался: {e}")),
                    crate::auth::Poll::Done(t) => {
                        if !alive() {
                            return;
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            with_ctx(|c| c.ui().global::<App>().set_restoring_login(true));
                        });
                        let account = Api::new(&t.access).account();
                        cfg.token = Some(t.access);
                        cfg.refresh_token = t.refresh;
                        cfg.token_expires = t.expires_in.map(|s| crate::config::now_secs().saturating_add(s));
                        if matches!(account, Err(AccountError::Forbidden)) {
                            let _ = slint::invoke_from_event_loop(move || {
                                with_ctx(|c| c.show_login_error("Яндекс Музыка отклонила запрос аккаунта (403)", false));
                            });
                            return;
                        }
                        let sealed = cfg.seal_credentials();
                        let _ = slint::invoke_from_event_loop(move || {
                            with_ctx(|c| c.finish_login(cfg, Some(sealed), account));
                        });
                        return;
                    }
                }
            }
            if alive() {
                set(String::new(), "Код устарел".into());
            }
        });
    }

    pub(crate) fn show_login_chooser(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_logged_out(true);
        app.set_login_chooser(true);
        app.set_restoring_login(false);
        app.set_login_retry(false);
        app.set_login_code(SharedString::new());
        app.set_login_error(SharedString::new());
    }

    fn login_choose(self: &Rc<Self>, svc: i32) {
        if !(0..=3).contains(&svc) || !self.st.borrow().cfg.service_enabled(svc) {
            return;
        }
        let ui = self.ui();
        let app = ui.global::<App>();
        match svc {
            0 => {
                app.set_login_chooser(false);
                if app.get_service() != 0 {
                    app.set_service(0);
                    crate::sc::set_last_service(0);
                    app.set_sc_account_open(false);
                    self.sc_refresh_account();
                    self.navigate(Page::Wave, None, true);
                }
                self.login_start();
            }
            1 | 2 | 3 => {
                app.set_login_chooser(false);
                app.set_restoring_login(false);
                app.set_login_retry(false);
                app.set_login_code(SharedString::new());
                app.set_login_error(SharedString::new());
                {
                    let mut st = self.st.borrow_mut();
                    st.cfg.yandex_login_skipped = true;
                    st.cfg.save();
                }
                app.set_logged_out(false);
                if app.get_service() == svc {
                    self.sc_refresh_account();
                    if svc == 2 || svc == 3 {
                        self.navigate(Page::ScPlaylists, None, true);
                        self.sc_load_playlists();
                    } else {
                        self.navigate(Page::ScHome, None, true);
                    }
                } else {
                    self.service(svc);
                }
                let _ = crate::config::log(format!("Вход: Яндекс пропущен — открыт сервис {svc}"));
            }
            _ => {}
        }
    }

    fn login_skip(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_login_chooser(false);
        app.set_restoring_login(false);
        app.set_login_retry(false);
        app.set_login_code(SharedString::new());
        app.set_login_error(SharedString::new());
        {
            let mut st = self.st.borrow_mut();
            st.cfg.yandex_login_skipped = true;
            st.cfg.save();
        }
        app.set_logged_out(false);
        if app.get_service() == 0 {
            let cfg = self.st.borrow().cfg.clone();
            let last = crate::sc::last_service();
            let target = [last, 1, 2, 3].into_iter().find(|&s| (1..=3).contains(&s) && cfg.service_enabled(s));
            if let Some(target) = target {
                self.service(target);
            }
        }
        let _ = crate::config::log("Вход: авторизация Яндекса пропущена".to_string());
    }

    fn finish_login(self: &Rc<Self>, cfg: Config, sealed: Option<bool>, account: Result<Account, AccountError>) {
        let token = cfg.token.clone();
        let saved = self.st.borrow_mut().cfg.apply_login(cfg, sealed);
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_restoring_login(false);
        app.set_login_code(SharedString::new());
        match (account, token) {
            (Ok(account), Some(token)) => {
                {
                    let mut st = self.st.borrow_mut();
                    st.cfg.yandex_login_skipped = false;
                    st.cfg.save();
                }
                self.st.borrow_mut().uid = account.uid.clone();
                app.set_logged_out(false);
                self.player.send(Cmd::Login { token, account });
                if cfg!(target_os = "macos") && !saved {
                    self.toast("Не удалось сохранить сеанс на этом Mac");
                }
            }
            (Err(AccountError::Forbidden), _) => {
                self.show_login_error("Яндекс Музыка отклонила запрос аккаунта (403)", false);
            }
            (Err(AccountError::Unavailable(error)), _) => {
                log(format!("Вход: {error}"));
                self.show_login_error("Не удалось подключиться к Яндекс Музыке", true);
            }
            _ => self.login_start(),
        }
    }

    fn show_login_error(&self, message: &str, retry_account: bool) {
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_restoring_login(false);
        app.set_login_code(SharedString::new());
        app.set_login_retry(retry_account);
        app.set_login_error(message.into());
    }

    fn login_or_retry(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_restoring_login() {
            return;
        }
        if app.get_login_retry() {
            app.set_restoring_login(true);
            restore_login(self.st.borrow().cfg.clone());
        } else {
            self.login_start();
        }
    }

    fn logout(self: &Rc<Self>) {
        let token = self.st.borrow().cfg.token.clone();
        if !self.st.borrow_mut().cfg.forget_login() {
            self.toast("Не удалось удалить файл сеанса");
            return;
        }
        if self.ui().global::<App>().get_quick_open() { self.quick_toggle(); }
        self.player.send(Cmd::Logout);
        {
            let mut st = self.st.borrow_mut();
            if let Some(token) = token {
                std::thread::spawn(move || match crate::auth::revoke(&token) {
                    Ok(()) => log("выход: токен отозван"),
                    Err(e) => log(format!("выход: токен не отозван: {e}")),
                });
            }
            st.net = None;
            // Выход из аккаунта: пульт Станции отключаем (токен будет отозван).
            if let Some(remote) = st.station.take() {
                remote.send(crate::station::RemoteCmd::Disconnect);
            }
            st.station_found.clear();
            st.station_resume = None;
            st.station_cover_id = None;
            st.station_track = None;
            st.cfg.station_id.clear();
            st.cfg.station_name.clear();
            let ui = self.ui();
            let app = ui.global::<App>();
            app.set_station_name(SharedString::new());
            app.set_station_connected(false);
            app.set_station_active(false);
            app.set_station_open(false);
            app.set_station_list(ModelRc::default());
            app.set_station_status(SharedString::new());
            st.pending_list = None;
            st.liked_artists.clear();
            st.liked_albums.clear();
            st.liked_playlists.clear();
            st.pending_entities.clear();
            st.entity_changes.clear();
            st.wheel.clear();
            st.cards.clear();
            st.grid.clear();
            st.coll_shown = None;
            st.search_timer = None;
            st.search_shown = None;
            st.results_key = None;
            st.results_shown = None;
            st.results.clear();
            st.menu_track = None;
            st.menu_playlists.clear();
            st.trailer = None;
            st.list_key = None;
            st.artist_key = None;
            st.playlists.clear();
            st.albums.clear();
            st.chart.clear();
            st.artist_tracks.clear();
            st.started = false;
            st.uid.clear();
            st.wave_filter_request += 1;
            st.wave_filters_applying = false;
            st.wave_rooms.clear();
            st.wave_room_request += 1;
            st.pins.clear();
            st.search_suggestions_shown = None;
            st.history.clear();
            st.forward.clear();
        }
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_login(SharedString::new());
        app.set_wheel(ModelRc::default());
        app.set_search_text(SharedString::new());
        app.set_menu_open(false);
        app.set_less_ai(false);
        crate::api::LESS_AI.store(false, Ordering::Relaxed);
        app.set_wave_filters_open(false);
        app.set_wave_rooms_open(false);
        app.set_wave_rooms_busy(false);
        app.set_wave_rooms(ModelRc::default());
        app.set_avatar(Image::default());
        app.set_pins(ModelRc::default());
        app.set_search_suggest(ModelRc::default());
        app.set_search_suggest_loading(false);
        app.set_fullscreen(false);
        self.navigate(Page::Wave, None, false);
        self.show_login_chooser();
    }

    fn menu_entry(&self, id: &str, text: &str, icon: Image, submenu: bool) -> MenuEntry {
        MenuEntry { id: id.into(), text: crate::i18n::tr(text).into(), icon, submenu }
    }

    // ---------- карточки ----------

    fn card_model(self: &Rc<Self>, block: &str, cards: &[Card], css: f32) -> ModelRc<CardItem> {
        let items: Vec<CardItem> = cards
            .iter()
            .map(|c| CardItem {
                title: c.title.clone().into(),
                subtitle: c.subtitle.clone().into(),
                round: c.round,
                year: c.year.clone().into(),
                likes: c.likes.map(group_digits).unwrap_or_default().into(),
                explicit: c.explicit,
                ..Default::default()
            })
            .collect();
        let model = Rc::new(VecModel::from(items));
        for (i, c) in cards.iter().enumerate() {
            self.load_cover(&model, i, c.covers.first().map(|s| s.as_str()), css, |r, img| r.cover = img);
            self.load_cover(&model, i, c.covers.get(1).map(|s| s.as_str()), css * 0.6, |r, img| r.cover2 = img);
            self.load_cover(&model, i, c.covers.get(2).map(|s| s.as_str()), css * 0.6, |r, img| r.cover3 = img);
        }
        self.st.borrow_mut().cards.insert(block.to_string(), cards.to_vec());
        ModelRc::from(model)
    }

    fn track_model(self: &Rc<Self>, tracks: &[Track]) -> ModelRc<TrackItem> {
        let model = Rc::new(VecModel::from(tracks.iter().map(|t| self.track_item(t)).collect::<Vec<_>>()));
        for (i, t) in tracks.iter().enumerate() {
            self.load_cover(&model, i, t.cover.as_deref(), 40.0, |r, img| r.cover = img);
        }
        ModelRc::from(model)
    }

    fn open_target(self: &Rc<Self>, target: &str, title: &str) {
        let (kind, _) = target.split_once(':').unwrap_or(("", ""));
        match kind {
            "album" | "playlist" => self.navigate(Page::List, Some(target.to_string()), true),
            "artist" => self.navigate(Page::Artist, Some(target.to_string()), true),
            "tag" => {
                let ui = self.ui();
                let app = ui.global::<App>();
                app.set_search_text(title.into());
                self.navigate(Page::Search, None, true);
                self.search_now(title.to_string());
            }
            _ => {}
        }
    }

    fn open_card(self: &Rc<Self>, block: &str, i: usize) {
        match block {
            "chart" => return self.navigate(Page::Chart, None, true),
            "artist-tracks" => {
                if let Some((id, _)) = self.current_artist() {
                    self.navigate(Page::List, Some(format!("artist-tracks:{id}")), true);
                }
                return;
            }
            "artist-more" => {
                let (x, y) = (self.ui().window().size().width as f32 / self.ui().window().scale_factor() / 2.0, 300.0);
                return self.open_artist_menu(x, y);
            }
            _ => {}
        }
        let card = self.st.borrow().cards.get(block).and_then(|c| c.get(i).cloned());
        if let Some(c) = card {
            self.open_target(&c.target, &c.title);
        }
    }

    // ---------- поиск ----------

    fn refresh_search(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let Some(net) = self.st.borrow().net.clone() else { return };
        if app.get_macos() {
            self.refresh_search_suggestions(&net);
        }
        match net.get("search-landing") {
            None => app.set_search_loading(true),
            Some(Err(e)) => {
                app.set_search_loading(false);
                self.toast(format!("Не удалось загрузить поиск: {e}"));
            }
            Some(Ok(data)) => {
                app.set_search_loading(false);
                if self.st.borrow().search_shown.as_ref().is_some_and(|d| Arc::ptr_eq(d, &data)) {
                    return;
                }
                self.st.borrow_mut().search_shown = Some(data.clone());
                let Data::SearchLanding(l) = &*data else { return };
                app.set_search_mixes(self.card_model("search-mixes", &l.mixes, 112.0));
                app.set_search_missed(self.card_model("search-missed", &l.missed, 186.0));
                app.set_search_newpl(self.card_model("search-newpl", &l.new_playlists, 186.0));
                app.set_search_history(self.card_model("search-history", &l.history, 186.0));
                let tracks: Vec<Track> = l.chart.iter().map(|c| c.track.clone()).collect();
                let rows = Rc::new(VecModel::from(
                    l.chart
                        .iter()
                        .map(|c| ChartRow {
                            item: self.track_item(&c.track),
                            pos: c.position.to_string().into(),
                            trend: match c.progress.as_str() {
                                "up" => 2,
                                "down" => 3,
                                "new" => 4,
                                _ => 1,
                            },
                        })
                        .collect::<Vec<_>>(),
                ));
                for (i, t) in tracks.iter().enumerate() {
                    let Some(uri) = t.cover.as_deref() else { continue };
                    let size = self.size_for(40.0);
                    let m = rows.clone();
                    self.images.get(&crate::api::pic(uri, size), size, move |img| {
                        if let Some(mut r) = m.row_data(i) {
                            r.item.cover = img.clone();
                            m.set_row_data(i, r);
                        }
                    });
                }
                app.set_search_chart(ModelRc::from(rows));
                self.st.borrow_mut().chart = tracks;
            }
        }
    }

    fn refresh_search_suggestions(&self, net: &Net) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let data = net.get("search-suggestions");
        app.set_search_suggest_loading(net.is_loading("search-suggestions"));
        let Some(Ok(data)) = data else { return };
        let Data::SearchSuggestions(suggestions) = &*data else { return };
        if self.st.borrow().search_suggestions_shown.as_ref().is_some_and(|shown| Arc::ptr_eq(shown, &data)) {
            return;
        }
        self.st.borrow_mut().search_suggestions_shown = Some(data.clone());
        let items = suggestions.iter().map(|text| SharedString::from(text.as_str())).collect::<Vec<_>>();
        app.set_search_suggest(ModelRc::from(Rc::new(VecModel::from(items))));
        let has_covers = app.get_search_suggest_cover_dark().size().width > 0 && app.get_search_suggest_cover_light().size().width > 0;
        if suggestions.is_empty() || has_covers {
            return;
        }
        let size = self.size_for(64.0);
        for (dark, uri) in [
            (true, "avatars.mds.yandex.net/get-music-misc/28592/img.69dcb1ef3dacc851cba63a44/%%"),
            (false, "avatars.mds.yandex.net/get-music-misc/34161/img.69daa855b357516550b967b1/%%"),
        ] {
            let weak = self.ui.clone();
            self.images.get(&crate::api::pic(uri, size), size, move |image| {
                if let Some(ui) = weak.upgrade() {
                    let app = ui.global::<App>();
                    if dark {
                        app.set_search_suggest_cover_dark(image.clone());
                    } else {
                        app.set_search_suggest_cover_light(image.clone());
                    }
                }
            });
        }
    }

    fn reload_search_suggestions(&self) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_search_suggest_loading() {
            return;
        }
        let Some(net) = self.st.borrow().net.clone() else { return };
        net.refresh("search-suggestions");
        self.refresh_search_suggestions(&net);
    }

    fn search_now(self: &Rc<Self>, text: String) {
        let ui = self.ui();
        let app = ui.global::<App>();
        self.st.borrow_mut().search_timer = None;
        let text = text.trim().to_string();
        app.set_searching(!text.is_empty());
        if text.is_empty() {
            self.st.borrow_mut().results_key = None;
            return;
        }
        let key = format!("search:all:{text}");
        if let Some(net) = self.st.borrow().net.as_ref() { net.retry_failed(&key); }
        self.st.borrow_mut().results_key = Some(key);
        self.st.borrow_mut().results_shown = None;
        self.refresh_results();
    }

    fn refresh_results(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let (net, key) = {
            let st = self.st.borrow();
            (st.net.clone(), st.results_key.clone())
        };
        let (Some(net), Some(key)) = (net, key) else { return };
        match net.get(&key) {
            None => app.set_results_loading(true),
            Some(Err(e)) => {
                app.set_results_loading(false);
                self.toast(format!("Поиск не удался: {e}"));
            }
            Some(Ok(data)) => {
                app.set_results_loading(false);
                if self.st.borrow().results_shown.as_ref().is_some_and(|d| Arc::ptr_eq(d, &data)) {
                    return;
                }
                self.st.borrow_mut().results_shown = Some(data.clone());
                let Data::Search(s) = &*data else { return };
                app.set_sr_tracks(self.track_model(&s.tracks));
                let artists: Vec<Card> = s.artists.iter().map(card_from_artist).collect();
                let albums: Vec<Card> = s.albums.iter().map(card_from_album).collect();
                let pls: Vec<Card> = s.playlists.iter().map(card_from_playlist).collect();
                app.set_sr_artists(self.card_model("sr-artists", &artists, 186.0));
                app.set_sr_albums(self.card_model("sr-albums", &albums, 186.0));
                app.set_sr_playlists(self.card_model("sr-playlists", &pls, 186.0));
                self.st.borrow_mut().results = s.tracks.clone();
            }
        }
    }

    // ---------- исполнитель ----------

    fn refresh_artist(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let (net, key) = {
            let st = self.st.borrow();
            (st.net.clone(), st.artist_key.clone())
        };
        let (Some(net), Some(key)) = (net, key) else { return };
        match net.get(&key) {
            None => app.set_ar_loading(true),
            Some(Err(e)) => {
                app.set_ar_loading(false);
                self.toast(format!("Не удалось загрузить исполнителя: {e}"));
            }
            Some(Ok(data)) => {
                app.set_ar_loading(false);
                if self.st.borrow().artist_shown.as_ref().is_some_and(|d| Arc::ptr_eq(d, &data)) {
                    return;
                }
                self.st.borrow_mut().artist_shown = Some(data.clone());
                let Data::Artist(a) = &*data else { return };
                app.set_ar_name(a.name.clone().into());
                app.set_ar_listeners(a.listeners.map(crate::net::listeners_word).unwrap_or_default().into());
                app.set_ar_tint(a.color.map(|c| Color::from_argb_u8(178, c[0], c[1], c[2])).unwrap_or(Color::from_argb_u8(0, 0, 0, 0)));
                app.set_ar_liked(self.st.borrow().liked_artists.contains(&a.id));
                app.set_ar_pinned(self.st.borrow().pins.iter().any(|p| p.target == key));
                app.set_ar_popular(self.track_model(&a.popular));
                let fam = if a.familiar_tracks > 0 || a.familiar_albums > 0 {
                    let mut s = tracks_word(a.familiar_tracks);
                    if a.familiar_albums > 0 {
                        s.push_str(&format!(" • {} {}", a.familiar_albums, plural(a.familiar_albums, "альбом", "альбома", "альбомов")));
                    }
                    s
                } else {
                    String::new()
                };
                app.set_ar_familiar(fam.into());
                app.set_ar_release(self.card_model("ar-release", a.release.as_slice(), 204.0));
                app.set_ar_studio(self.card_model("ar-studio", &a.studio, 191.0));
                app.set_ar_albums(self.card_model("ar-albums", &a.albums, 191.0));
                app.set_ar_playlists(self.card_model("ar-playlists", &a.playlists, 191.0));
                app.set_ar_compilations(self.card_model("ar-compilations", &a.compilations, 191.0));
                app.set_ar_similar(self.card_model("ar-similar", &a.similar, 191.0));
                if let Some(uri) = &a.cover {
                    let size = self.size_for(204.0);
                    let w = self.ui.clone();
                    let k = key.clone();
                    self.images.get(&crate::api::pic(uri, size), size, move |img| {
                        with_ctx(|c| {
                            if c.st.borrow().artist_key.as_deref() == Some(k.as_str()) {
                                if let Some(ui) = w.upgrade() {
                                    ui.global::<App>().set_ar_cover(img.clone());
                                }
                            }
                        })
                    });
                }
                self.st.borrow_mut().artist_tracks = a.popular.clone();
                self.update_artist_current();
            }
        }
    }

    fn current_artist(&self) -> Option<(String, String)> {
        let data = self.st.borrow().artist_shown.clone()?;
        let Data::Artist(a) = &*data else { return None };
        Some((a.id.clone(), a.name.clone()))
    }

    fn update_artist_current(&self) {
        let s = self.player.state();
        let cur = s.track.as_ref().and_then(|t| self.st.borrow().artist_tracks.iter().position(|x| x.id == t.id));
        self.ui().global::<App>().set_ar_current(cur.map(|i| i as i32).unwrap_or(-1));
    }

    fn play_tracks(self: &Rc<Self>, tracks: Vec<Track>, start: usize, kind: ListKind, id: &str, title: &str) {
        if tracks.is_empty() {
            return;
        }
        if let Some(t) = tracks.get(start) {
            if self.station_play(&t.id) {
                return;
            }
        }
        if self.player.state().track.as_ref().map(|t| t.id.as_str()) == tracks.get(start).map(|t| t.id.as_str()) {
            self.player.send(Cmd::PlayPause);
            return;
        }
        self.player.send(Cmd::PlayList {
            source: Source::List { kind, id: id.to_string(), title: title.to_string() },
            tracks: tracks.into(),
            start,
            selected: true,
            after: After::Wave(Source::Wave),
        });
        self.start();
    }

    // ---------- меню трека ----------

    fn open_track_menu(self: &Rc<Self>, x: f32, y: f32) {
        let t = if self.ui().global::<App>().get_station_active() {
            self.st.borrow().station_track.clone()
        } else {
            self.player.state().track
        };
        let Some(t) = t else { return };
        self.open_menu_for(t, x, y, false);
    }

    fn open_menu_for(self: &Rc<Self>, t: Track, x: f32, y: f32, below: bool) {
        let ui = self.ui();
        let icons = ui.global::<Icons>();
        let liked = self.player.is_liked(&t.id);
        let station_current = ui.global::<App>().get_station_active() && ui.global::<App>().get_track_id().as_str() == t.id;
        let current = station_current || self.player.state().track.is_some_and(|c| c.id == t.id);
        let mut items = vec![
            self.menu_entry("like", if liked { "Удалить из «Мне нравится»" } else { "Нравится" }, if liked { icons.get_m_liked() } else { icons.get_m_like() }, false),
            self.menu_entry("trailer", "Трейлер", icons.get_m_trailer(), false),
            self.menu_entry("vibe", "Моя волна по треку", icons.get_m_vibe(), false),
            self.menu_entry("download", "Скачать", icons.get_m_download(), false),
            self.menu_entry("next", "Играть следующим", icons.get_m_play_next(), false),
            self.menu_entry("last", "Добавить в конец очереди", icons.get_m_play_last(), false),
        ];
        if current {
            items.push(self.menu_entry("dislike", "Не нравится", icons.get_m_dislike(), false));
        }
        items.push(self.menu_entry("playlist", "Добавить в плейлист", icons.get_m_add_playlist(), true));
        if current && crate::anticensor::has_lyrics(&t) {
            items.push(self.menu_entry("lyrics", "Показать текст песни", icons.get_m_lyrics(), false));
        }
        items.push(self.menu_entry("share", "Поделиться", icons.get_m_share(), true));
        if t.album_id.is_some() {
            items.push(self.menu_entry("album", "Перейти к альбому", icons.get_m_album(), false));
        }
        if !t.artist_list.is_empty() {
            items.push(self.menu_entry("artist", "Перейти к исполнителю", icons.get_m_artist(), false));
        }
        if t.artist_list.iter().any(|a| !a.id.is_empty()) {
            items.push(self.menu_entry("choose-block", "Фильтр исполнителей", icons.get_m_dislike(), false));
        }
        items.push(self.menu_entry("info", "О треке", icons.get_m_info(), false));
        items.push(self.menu_entry("complain", "Сообщить о проблеме", icons.get_m_complain(), false));
        self.st.borrow_mut().menu_track = Some(t);
        self.show_menu(items, x, y, below);
        self.load_menu_playlists();
    }

    fn account_action(self: &Rc<Self>, id: &str) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if let Some(l) = id.strip_prefix("lang:") {
            crate::api::set_lang(l);
            crate::i18n::set_lang(l);
            app.set_lang(l.into());
            ui.global::<T>().set_lang(l.into());
            let mut st = self.st.borrow_mut();
            st.cfg.lang = l.to_string();
            st.cfg.save();
            return;
        }
        if let Some(mode) = id.strip_prefix("theme:") {
            let dark = match mode {
                "dark" => true,
                "light" => false,
                _ => !sys::system_light_theme(),
            };
            app.set_theme_mode(mode.into());
            {
                let mut st = self.st.borrow_mut();
                st.dark = dark;
                st.cfg.theme = mode.to_string();
                st.cfg.save();
            }
            ui.global::<Theme>().set_dark(app.get_page() == Page::Wave || dark || app.get_service() != 0);
            return;
        }
        if id == "explicit" {
            let allow = !app.get_allow_explicit();
            app.set_allow_explicit(allow);
            self.player.send(Cmd::AllowExplicit(allow));
            let mut st = self.st.borrow_mut();
            st.cfg.allow_explicit = allow;
            st.cfg.save();
            drop(st);
            crate::api::ALLOW_EXPLICIT.store(allow, Ordering::Relaxed);
            crate::anticensor::invalidate();
            self.catalog_changed();
            return;
        }
        app.set_account_open(false);
        match id {
            "account" => sys::open_url("https://id.yandex.ru"),
            "settings" => self.navigate(Page::Settings, None, true),
            "support" => sys::open_url(SUPPORT_CHAT),
            _ => {}
        }
    }

    fn change_rules(&self, edit: impl FnOnce(&mut crate::playback_rules::PlaybackRules)) {
        let mut st = self.st.borrow_mut();
        edit(&mut st.cfg.playback_rules);
        show_playback_rules(&self.ui().global::<App>(), &st.cfg.playback_rules);
        self.player.send(Cmd::Rules(st.cfg.playback_rules.clone()));
        st.cfg.save();
    }

    fn toggle_block(&self, id: &str, name: &str) {
        self.change_rules(|rules| {
            if rules.blocked.remove(id).is_none() {
                rules.blocked.insert(id.to_owned(), name.to_owned());
            }
        });
    }

    fn setting(self: &Rc<Self>, id: &str) {
        if let Some(artist) = id.strip_prefix("unblock:") {
            self.change_rules(|r| { r.blocked.remove(artist); });
            return;
        }
        let ui = self.ui();
        let app = ui.global::<App>();
        match id {
            "unique-wave" => self.change_rules(|r| r.unique_wave = !r.unique_wave),
            "anticensor" => {
                let mut st = self.st.borrow_mut();
                st.cfg.anticensor = !st.cfg.anticensor;
                crate::anticensor::set_enabled(st.cfg.anticensor);
                app.set_anticensor(st.cfg.anticensor);
                self.player.send(Cmd::Anticensor(st.cfg.anticensor));
                st.cfg.save();
                drop(st);
                self.catalog_changed();
            }
            "update-catalog" => {
                if app.get_catalog_updating() { return; }
                app.set_catalog_updating(true);
                std::thread::spawn(|| {
                    let result = crate::anticensor::refresh();
                    let _ = slint::invoke_from_event_loop(move || with_ctx(|ctx| {
                        let ui = ctx.ui();
                        let app = ui.global::<App>();
                        app.set_catalog_updating(false);
                        match result {
                            Ok(count) => {
                                app.set_catalog_count(count as i32);
                                ctx.player.send(Cmd::CatalogUpdated);
                                ctx.catalog_changed();
                                ctx.toast("Каталог обновлён");
                            }
                            Err(error) => {
                                crate::config::log(format!("анти-цензура: {error}"));
                                ctx.toast("Не удалось обновить каталог. Доступна предыдущая версия");
                            }
                        }
                    }));
                });
            }
            "advanced-automix" => {
                let mut st = self.st.borrow_mut();
                st.cfg.advanced_automix = !st.cfg.advanced_automix;
                app.set_advanced_automix(st.cfg.advanced_automix);
                crate::crossfade::models::set_enabled(st.cfg.crossfade && st.cfg.advanced_automix);
                self.player.send(Cmd::AdvancedAutomix);
                st.cfg.save();
            }
            "crossfade" => {
                let mut st = self.st.borrow_mut();
                st.cfg.crossfade = !st.cfg.crossfade;
                app.set_crossfade(st.cfg.crossfade);
                crate::crossfade::models::set_enabled(st.cfg.crossfade && st.cfg.advanced_automix);
                self.player.send(Cmd::Crossfade(if st.cfg.crossfade { st.cfg.crossfade_seconds.clamp(1, 24) } else { 0 }));
                st.cfg.save();
            }
            "block-features" => self.change_rules(|r| r.block_features = !r.block_features),
            "skip-speed" => self.change_rules(|r| r.skip_speed = !r.skip_speed),
            "skip-remix" => self.change_rules(|r| r.skip_remix = !r.skip_remix),
            "skip-live" => self.change_rules(|r| r.skip_live = !r.skip_live),
            "stop-at-end" => self.change_rules(|r| r.stop_at_end = !r.stop_at_end),
            "clear" => {
                self.images.clear();
                sys::release_memory();
                self.toast("Память очищена");
            }
            "mode:smooth" | "mode:lite" => {
                let lite = id == "mode:lite";
                apply_mode(&ui, lite);
                self.lite.set(lite);
                self.images.set_lite(lite);
                if lite {
                    sys::release_memory();
                }
                let mut st = self.st.borrow_mut();
                st.cfg.mode = if lite { "lite" } else { "smooth" }.to_string();
                st.cfg.save();
            }
            "less-ai" => {
                let on = !app.get_less_ai();
                app.set_less_ai(on);
                crate::api::LESS_AI.store(on, std::sync::atomic::Ordering::Relaxed);
                let Some(net) = self.st.borrow().net.clone() else { return };
                crate::net::background(move || {
                    if let Err(e) = net.api.set_account_setting("aiContentReductionEnabled", if on { "true" } else { "false" }) {
                        net.say(format!("Не удалось сохранить настройку: {e}"));
                    }
                });
            }
            "download-dir" => {
                let cur = music_dir(&self.st.borrow().cfg).display().to_string();
                let Some(dir) = sys::pick_folder(ui.window(), &crate::i18n::tr("Папка для скачивания"), &cur) else { return };
                app.set_download_dir(dir.clone().into());
                let mut st = self.st.borrow_mut();
                st.cfg.download_dir = dir;
                st.cfg.save();
            }
            "download-flac" => {
                let on = !app.get_download_flac();
                app.set_download_flac(on);
                let mut st = self.st.borrow_mut();
                st.cfg.download_flac = on;
                st.cfg.save();
            }
            "hidden-blocks" => {
                {
                    let mut st = self.st.borrow_mut();
                    st.cfg.hidden_blocks.clear();
                    st.cfg.save();
                }
                app.set_hidden_blocks(SharedString::new());
                self.toast("Скрытые блоки снова на главной");
            }
            "about" => { app.set_about_open(true); }
            "station" => {
                app.set_station_open(true);
                if app.get_station_name().is_empty() {
                    self.station_discover();
                }
            }
            "project-repository" if !crate::update::REPOSITORY.is_empty() => {
                sys::open_url(crate::update::REPOSITORY);
            }
            "project-releases" if !crate::update::REPOSITORY.is_empty() => {
                sys::open_url(&crate::update::releases_url());
            }
            "project-support" => sys::open_url("https://t.me/dozhr"),
            "discord" => {
                let on = !app.get_discord_on();
                app.set_discord_on(on);
                self.discord.cfg.lock().unwrap().enabled = on;
                let mut st = self.st.borrow_mut();
                st.cfg.discord_enabled = on;
                st.cfg.save();
            }
            "autostart" => {
                let on = !app.get_autostart();
                if sys::set_autostart(on) {
                    app.set_autostart(on);
                } else {
                    self.toast("Не удалось изменить автозапуск");
                }
            }
            "check-updates" => {
                let on = !app.get_check_updates();
                app.set_check_updates(on);
                crate::update::ENABLED.store(on, Ordering::Relaxed);
                if !on {
                    app.set_update_version(SharedString::new());
                    UPDATE.with(|u| *u.borrow_mut() = None);
                }
                let mut st = self.st.borrow_mut();
                st.cfg.check_updates = on;
                st.cfg.save();
            }
            "logout" => self.logout(),
            _ => {}
        }
    }

    /// Меню «…» в шапке альбома или плейлиста.
    fn open_list_menu(self: &Rc<Self>, x: f32, y: f32) {
        let Some(data) = self.list() else { return };
        let Data::List(l) = &*data else { return };
        let ui = self.ui();
        let icons = ui.global::<Icons>();
        let app = ui.global::<App>();
        let pinned = self.list_target().is_some_and(|t| self.is_pinned(&t));
        let liked = app.get_list_liked();
        let likes = l.kind == ListKind::Likes;
        let mut items = vec![self.menu_entry(
            "list-pin",
            if pinned { "Открепить" } else { "Закрепить" },
            if pinned { icons.get_m_unpin() } else { icons.get_m_pin() },
            false,
        )];
        if !likes && !app.get_list_own() {
            items.push(self.menu_entry(
                "list-like",
                if liked { "Удалить из коллекции" } else { "Нравится" },
                if liked { icons.get_m_liked() } else { icons.get_m_like() },
                false,
            ));
        }
        if !likes {
            items.push(self.menu_entry("list-trailer", "Трейлер", icons.get_m_trailer(), false));
            let vibe = if l.album.is_some() { "Моя волна по альбому" } else { "Моя волна по плейлисту" };
            items.push(self.menu_entry("list-vibe", vibe, icons.get_m_vibe(), false));
        }
        if !l.tracks.is_empty() {
            items.push(self.menu_entry("list-playlist", "Добавить в плейлист", icons.get_m_add_playlist(), true));
        }
        items.push(self.menu_entry("list-share", "Поделиться", icons.get_m_share(), true));
        if app.get_list_own() {
            items.push(self.menu_entry("list-rename", "Изменить название", icons.get_pencil(), false));
            let desc = if app.get_list_desc_raw().is_empty() { "Добавить описание" } else { "Изменить описание" };
            items.push(self.menu_entry("list-describe", desc, icons.get_edit(), false));
            let poster = if app.get_list_cover().size().width > 0 { "Изменить обложку" } else { "Добавить обложку" };
            items.push(self.menu_entry("list-cover", poster, icons.get_upload(), false));
            items.push(self.menu_entry("list-delete", "Удалить плейлист", icons.get_bucket_small(), false));
        }
        // Без трека menu_playlist добавит весь открытый список.
        self.st.borrow_mut().menu_track = None;
        self.show_menu(items, x, y, true);
        self.load_menu_playlists();
    }

    /// Цель закрепа открытого списка; «Мне нравится» — плейлист 3 владельца.
    fn list_target(&self) -> Option<String> {
        let st = self.st.borrow();
        match st.list_key.as_deref()? {
            "likes" => Some(format!("playlist:{}:3", st.uid)),
            k => Some(k.strip_prefix("artist-tracks:").or_else(|| k.strip_prefix("familiar:")).map_or_else(|| k.to_string(), |id| format!("artist:{id}"))),
        }
    }

    fn is_pinned(&self, target: &str) -> bool {
        self.st.borrow().pins.iter().any(|p| p.target == target)
    }

    fn toggle_pin(self: &Rc<Self>, target: String) {
        let Some(net) = self.st.borrow().net.clone() else { return };
        let pin = !self.is_pinned(&target);
        let ui = self.ui();
        let app = ui.global::<App>();
        if target.starts_with("artist:") {
            app.set_ar_pinned(pin);
        } else {
            app.set_pinned(pin);
        }
        crate::net::background(move || {
            if let Err(e) = net.api.pin(&target, pin) {
                net.say(format!("Не удалось закрепить: {e}"));
            }
            Self::reload_pins(&net);
        });
    }

    /// Свой открытый плейлист: (uid, kind, название).
    fn own_playlist(&self) -> Option<(String, String, String)> {
        let data = self.list()?;
        let Data::List(l) = &*data else { return None };
        let p = l.playlist.as_ref()?;
        (p.uid == self.st.borrow().uid).then(|| (p.uid.clone(), p.kind.clone(), p.title.clone()))
    }

    /// После правки на сервере: перечитать плейлист, список плейлистов и коллекцию.
    fn refresh_playlist(net: &Net, uid: &str, kind: &str) {
        net.refresh(&format!("playlist:{uid}:{kind}"));
        net.refresh("playlists");
        net.refresh("collection");
    }

    /// `field` — `name` или `description`.
    fn list_save(self: &Rc<Self>, field: &'static str, text: String) {
        let Some((uid, kind, _)) = self.own_playlist() else { return };
        let Some(net) = self.st.borrow().net.clone() else { return };
        let ui = self.ui();
        let app = ui.global::<App>();
        let text = text.trim().to_string();
        if field == "name" {
            if text.is_empty() || text == app.get_list_title().as_str() {
                return;
            }
            app.set_list_title(text.clone().into());
            let target = format!("playlist:{uid}:{kind}");
            let mut pins = self.st.borrow().pins.clone();
            if let Some(p) = pins.iter_mut().find(|p| p.target == target) {
                p.title = text.clone();
                self.set_pins(pins);
            }
        } else {
            if text == app.get_list_desc_raw().as_str() {
                return;
            }
            app.set_list_desc_raw(text.clone().into());
            let shown = if text.is_empty() { format!("{} ...", crate::i18n::tr("Добавить описание")) } else { text.clone() };
            app.set_list_desc(shown.into());
        }
        crate::net::background(move || {
            match net.api.set_playlist_field(&uid, &kind, field, &text) {
                Ok(()) => {}
                Err(e) => {
                    let what = if field == "name" { "Не удалось изменить название плейлиста" } else { "Не удалось изменить описание плейлиста" };
                    net.say(format!("{}: {e}", crate::i18n::tr(what)));
                }
            }
            Self::refresh_playlist(&net, &uid, &kind);
            Self::reload_pins(&net);
        });
    }

    fn reload_pins(net: &Net) {
        if let Ok(p) = net.api.pins() {
            let net = net.clone();
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                if c.current_session(&net) { c.set_pins(p); }
            }));
        }
    }

    fn list_change_cover(self: &Rc<Self>) {
        let Some((uid, kind, _)) = self.own_playlist() else { return };
        let Some(net) = self.st.borrow().net.clone() else { return };
        let ui = self.ui();
        let Some(path) = sys::pick_image(ui.window(), &crate::i18n::tr("Изменить обложку")) else { return };
        crate::net::background(move || {
            let res = std::fs::read(&path).map_err(|e| e.to_string()).and_then(|bytes| {
                // Ограничение оригинала: файл до 20 МБ.
                if bytes.len() > 20_000_000 {
                    return Err("файл больше 20 МБ".to_string());
                }
                net.api.upload_playlist_cover(&uid, &kind, &path, bytes)
            });
            if let Err(e) = res {
                net.say(format!("{}: {e}", crate::i18n::tr("Не удалось изменить обложку плейлиста")));
            }
            Self::refresh_playlist(&net, &uid, &kind);
            Self::reload_pins(&net);
        });
    }

    fn list_remove_track(self: &Rc<Self>, row: usize) {
        let Some((uid, kind, title)) = self.own_playlist() else { return };
        let Some(net) = self.st.borrow().net.clone() else { return };
        let Some(at) = self.tracks.index(row) else { return };
        let Some(t) = self.list().and_then(|d| match &*d {
            Data::List(l) => l.tracks.get(at).cloned(),
            _ => None,
        }) else {
            return;
        };
        crate::net::background(move || {
            match net.api.remove_from_playlist(&uid, &kind, &t) {
                Ok(()) => net.say(format!("Трек «{}» удален из плейлиста «{title}»", t.title)),
                Err(e) => net.say(format!("{}: {e}", crate::i18n::tr("Не удалось удалить трек из плейлиста"))),
            }
            Self::refresh_playlist(&net, &uid, &kind);
        });
    }

    fn list_delete(self: &Rc<Self>) {
        let Some((uid, kind, _)) = self.own_playlist() else { return };
        let Some(net) = self.st.borrow().net.clone() else { return };
        let target = format!("playlist:{uid}:{kind}");
        if self.is_pinned(&target) {
            let p: Vec<_> = self.st.borrow().pins.iter().filter(|p| p.target != target).cloned().collect();
            self.set_pins(p);
        }
        self.go_back();
        crate::net::background(move || {
            if let Err(e) = net.api.delete_playlist(&uid, &kind) {
                net.say(format!("{}: {e}", crate::i18n::tr("Не удалось удалить плейлист")));
            }
            net.refresh("playlists");
            net.refresh("collection");
            Self::reload_pins(&net);
        });
    }

    fn sync_entity_likes(&self) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let st = self.st.borrow();
        if let Some((id, _)) = self.current_artist() {
            app.set_ar_liked(st.liked_artists.contains(&id));
        }
        if let Some(Data::List(l)) = st.list_shown.as_deref() {
            if let Some(a) = &l.album {
                app.set_list_liked(st.liked_albums.contains(&a.id));
            } else if let Some(p) = &l.playlist {
                app.set_list_liked(st.liked_playlists.contains(&format!("playlist:{}:{}", p.uid, p.kind)));
            }
        }
    }

    fn like_entity(&self, kind: &'static str, id: String, key: String, title: String, liked: bool) {
        let Some(net) = self.st.borrow().net.clone() else { return };
        let request = format!("{kind}:{id}");
        if !self.st.borrow_mut().pending_entities.insert(request.clone()) { return; }
        crate::net::background(move || {
            let result = net.api.like_entity(&net.uid, kind, &id, !liked);
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                if !c.current_session(&net) { return; }
                c.st.borrow_mut().pending_entities.remove(&request);
                if let Err(e) = result { return c.toast(format!("Не удалось сохранить: {e}")); }
                {
                    let mut st = c.st.borrow_mut();
                    st.entity_changes.insert((kind.to_owned(), key.clone()), liked);
                    st.mark_entity(kind, key, liked);
                }
                c.sync_entity_likes();
                net.refresh("collection");
                if kind == "playlists" { net.refresh("playlists"); }
                c.toast(if liked { format!("«{title}» в коллекции") } else { format!("«{title}» удалён из коллекции") });
            }));
        });
    }

    fn list_like(self: &Rc<Self>) {
        let Some(data) = self.list() else { return };
        let Data::List(l) = &*data else { return };
        let (kind, id, key) = match (&l.playlist, &l.album) {
            (Some(p), _) => ("playlists", format!("{}:{}", p.uid, p.kind), format!("playlist:{}:{}", p.uid, p.kind)),
            (_, Some(a)) => ("albums", a.id.clone(), a.id.clone()),
            _ => return,
        };
        self.like_entity(kind, id, key, l.title.clone(), !self.ui().global::<App>().get_list_liked());
    }

    /// Ссылка на открытый список или код для вставки на сайт.
    fn list_link(&self, html: bool) -> Option<String> {
        let data = self.list()?;
        let Data::List(l) = &*data else { return None };
        let uid = self.st.borrow().uid.clone();
        let (page, frame) = match (&l.playlist, &l.album) {
            (Some(p), _) => {
                let owner = if p.login.is_empty() { &p.uid } else { &p.login };
                (format!("users/{owner}/playlists/{}", p.kind), format!("playlist/{owner}/{}", p.kind))
            }
            (_, Some(a)) => (format!("album/{}", a.id), format!("album/{}", a.id)),
            _ => (format!("users/{uid}/playlists/3"), format!("playlist/{uid}/3")),
        };
        let url = format!("https://music.yandex.ru/{page}");
        Some(if html { iframe_code(&frame, 614, 450, &format!("<a href=\"{url}\">{}</a>", l.title)) } else { url })
    }

    fn open_artist_menu(self: &Rc<Self>, x: f32, y: f32) {
        let ui = self.ui();
        let icons = ui.global::<Icons>();
        let blocked = self.current_artist().is_some_and(|(id, _)| self.st.borrow().cfg.playback_rules.blocked.contains_key(&id));
        let items = vec![
            self.menu_entry("artist-block", if blocked { "Разблокировать исполнителя" } else { "Блокировать исполнителя" }, icons.get_m_dislike(), false),
            self.menu_entry("artist-vibe", "Моя волна по исполнителю", icons.get_m_vibe(), false),
            self.menu_entry("artist-share", "Поделиться", icons.get_m_share(), false),
        ];
        self.show_menu(items, x, y, false);
    }

    fn show_menu(&self, items: Vec<MenuEntry>, x: f32, y: f32, below: bool) {
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_menu_themed(app.get_page() != Page::Wave && !app.get_fullscreen());
        app.set_menu_below(below);
        app.set_menu_items(ModelRc::from(Rc::new(VecModel::from(items))));
        app.set_menu_x(x);
        app.set_menu_y(y);
        app.set_submenu_open(-1);
        app.set_menu_open(true);
    }

    fn load_menu_playlists(self: &Rc<Self>) {
        let Some(net) = self.st.borrow().net.clone() else { return };
        let uid = self.st.borrow().uid.clone();
        if let Some(Ok(data)) = net.get("playlists") {
            if let Data::Playlists(pls) = &*data {
                let own: Vec<Playlist> = pls.iter().filter(|p| p.uid == uid).cloned().collect();
                let names: Vec<SharedString> = own.iter().map(|p| SharedString::from(p.title.as_str())).collect();
                self.ui().global::<App>().set_menu_playlists(ModelRc::from(Rc::new(VecModel::from(names))));
                self.st.borrow_mut().menu_playlists = own;
            }
        }
    }

    fn menu_action(self: &Rc<Self>, id: &str) {
        if let Some(rest) = id.strip_prefix("artist-") {
            let Some((aid, name)) = self.current_artist() else { return };
            match rest {
                "block" => self.toggle_block(&aid, &name),
                "vibe" => {
                    if self.station_blocks_local() { return; }
                    self.player.send(Cmd::Wave(Source::Seed { station: format!("artist:{aid}"), header: "Моя волна по исполнителю".into(), title: name }));
                    self.start();
                }
                "share" => {
                    sys::copy_text(&format!("https://music.yandex.ru/artist/{aid}"));
                    self.toast("Ссылка скопирована");
                }
                _ => {}
            }
            return;
        }
        if let Some(rest) = id.strip_prefix("list-") {
            match rest {
                "pin" => {
                    if let Some(t) = self.list_target() {
                        self.toggle_pin(t);
                    }
                }
                "like" => self.list_like(),
                "trailer" => self.ui().global::<App>().invoke_list_trailer(),
                "vibe" => {
                    let Some(data) = self.list() else { return };
                    let Data::List(l) = &*data else { return };
                    let (station, header) = match (&l.playlist, &l.album) {
                        (Some(p), _) => (format!("playlist:{}_{}", p.uid, p.kind), "Моя волна по плейлисту"),
                        (_, Some(a)) => (format!("album:{}", a.id), "Моя волна по альбому"),
                        _ => return,
                    };
                    if self.station_blocks_local() { return; }
                    self.player.send(Cmd::Wave(Source::Seed { station, header: header.into(), title: l.title.clone() }));
                    self.start();
                }
                "rename" => self.ui().global::<App>().set_list_edit_request(1),
                "describe" => self.ui().global::<App>().set_list_edit_request(2),
                "cover" => self.list_change_cover(),
                "delete" => self.list_delete(),
                "share-link" | "share-html" => {
                    if let Some(s) = self.list_link(rest == "share-html") {
                        sys::copy_text(&s);
                        self.toast(if rest == "share-html" { "HTML-код скопирован" } else { "Ссылка скопирована" });
                    }
                }
                _ => {}
            }
            return;
        }
        let Some(t) = self.st.borrow().menu_track.clone() else { return };
        if id == "choose-block" {
            let ui = self.ui();
            let app = ui.global::<App>();
            let st = self.st.borrow();
            let entries = t.artist_list.iter().filter(|a| !a.id.is_empty()).map(|artist| {
                let verb = if st.cfg.playback_rules.blocked.contains_key(&artist.id) { "Разблокировать" } else { "Блокировать" };
                self.menu_entry(&format!("block:{}", artist.id), &format!("{verb} · {}", artist.name), ui.global::<Icons>().get_m_artist(), false)
            }).collect();
            self.show_menu(entries, app.get_menu_x(), app.get_menu_y(), app.get_menu_below());
            return;
        }
        if let Some(aid) = id.strip_prefix("block:") {
            if let Some(artist) = t.artist_list.iter().find(|a| a.id == aid) { self.toggle_block(aid, &artist.name); }
            return;
        }
        let net = self.st.borrow().net.clone();
        match id {
            "like" => self.like(t),
            "trailer" => self.play_trailer(format!("tracks/{}", t.id)),
            "vibe" => {
                if self.station_blocks_local() { return; }
                self.player.send(Cmd::Wave(Source::Seed { station: format!("track:{}", t.id), header: "Моя волна по треку".into(), title: t.title.clone() }));
                self.start();
            }
            "download" => {
                let Some(net) = net else { return };
                let api = net.api.clone();
                let dir = music_dir(&self.st.borrow().cfg);
                let flac = self.st.borrow().cfg.download_flac;
                let enabled = crate::anticensor::enabled();
                let audio = self.player.current_audio().filter(|(id, _)| id == &t.id).map(|(_, buf)| buf);
                self.toast(format!("Скачиваем «{}»", t.title));
                crate::net::background(move || {
                    let res = save_track(&api, &dir, &t, flac, audio, enabled);
                    net.say(match res {
                        Ok(p) => format!("Сохранено: {}", p.display()),
                        Err(e) => format!("Не удалось скачать: {e}"),
                    });
                });
            }
            "next" => {
                self.player.send(Cmd::Enqueue { track: t, next: true });
                self.toast("Трек будет следующим");
            }
            "last" => {
                self.player.send(Cmd::Enqueue { track: t, next: false });
                self.toast("Трек добавлен в конец очереди");
            }
            "dislike" => self.player.send(Cmd::Dislike),
            "lyrics" => self.open_fullscreen(2),
            "share-link" => {
                sys::copy_text(&track_link(&t));
                self.toast("Ссылка скопирована");
            }
            "share-html" => {
                let frame = match &t.album_id {
                    Some(a) => format!("album/{a}/track/{}", t.id),
                    None => format!("track/{}", t.id),
                };
                let mut msg = format!("<a href=\"{}\">{}</a>", track_link(&t), t.title);
                if let Some(a) = t.artist_list.first() {
                    msg += &format!(" — <a href=\"https://music.yandex.ru/artist/{}\">{}</a>", a.id, a.name);
                }
                sys::copy_text(&iframe_code(&frame, 614, 244, &msg));
                self.toast("HTML-код скопирован");
            }
            "album" => {
                if let Some(a) = &t.album_id {
                    self.ui().global::<App>().set_fullscreen(false);
                    self.navigate(Page::List, Some(format!("album:{a}")), true);
                }
            }
            "artist" => {
                if let Some(a) = t.artist_list.first() {
                    if !self.open_sc_artist_ref(&t.id, &a.id, &a.name) {
                        self.ui().global::<App>().set_fullscreen(false);
                        self.navigate(Page::Artist, Some(format!("artist:{}", a.id)), true);
                    }
                }
            }
            "info" => self.toast(format!("{} — {} · {}", t.artists, t.title, mmss(t.duration_ms as f32 / 1000.0))),
            "complain" => sys::open_url("https://yandex.ru/support/music/"),
            _ => {}
        }
    }

    fn menu_playlist(self: &Rc<Self>, i: usize) {
        let (t, pl, net) = {
            let st = self.st.borrow();
            (st.menu_track.clone(), st.menu_playlists.get(i).cloned(), st.net.clone())
        };
        let (Some(pl), Some(net)) = (pl, net) else { return };
        if let Some(t) = t {
            let title = t.title.clone();
            net.add_to_playlist(&pl, vec![t], title);
            return;
        }
        // Меню открыто у альбома или плейлиста — добавляем все его треки.
        let Some(data) = self.list() else { return };
        let Data::List(l) = &*data else { return };
        if !l.tracks.is_empty() {
            net.add_to_playlist(&pl, l.tracks.to_vec(), l.title.clone());
        }
    }

    // ---------- полноэкранный плеер ----------

    fn open_fullscreen(self: &Rc<Self>, mode: i32) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if self.player.state().track.is_none() && self.st.borrow().station.is_none() {
            return;
        }
        app.set_fs_mode(mode);
        app.set_fullscreen(true);
        self.fs_controls_touch();
        if mode == 1 { self.sync_queue(&self.player.state()); }
        app.set_menu_open(false);
        self.load_cover_big();
        self.sync_lyrics();
    }

    /// Мышь двигалась в полноэкранном режиме: показать управление и спрятать через 2,6 с.
    fn fs_controls_touch(self: &Rc<Self>) {
        let ui = self.ui();
        ui.global::<App>().set_fs_controls_visible(true);
        if let Some(t) = &self.st.borrow().fs_controls_timer {
            t.restart();
            return;
        }
        let weak = self.ui.clone();
        let t = Timer::default();
        t.start(TimerMode::SingleShot, Duration::from_millis(2600), move || {
            if let Some(ui) = weak.upgrade() {
                let app = ui.global::<App>();
                if app.get_fullscreen() && app.get_playing() {
                    app.set_fs_controls_visible(false);
                }
            }
        });
        self.st.borrow_mut().fs_controls_timer = Some(t);
    }

    fn load_cover_big(self: &Rc<Self>) {
        let ui = self.ui();
        ui.global::<App>().set_cover_big(Image::default());
        // Пульт Станции активен: большая обложка — от трека колонки, а не локального плеера.
        let station = self.st.borrow().station.is_some();
        let track = if station { self.st.borrow().station_track.clone() } else { self.player.state().track };
        let Some(t) = track else { return };
        let size = self.size_for(720.0);
        let Some(url) = t.cover_url(size) else { return };
        let w = self.ui.clone();
        let id = t.id.clone();
        self.images.get(&url, size, move |img| {
            with_ctx(|c| {
                let same = if station {
                    c.ui().global::<App>().get_track_id().as_str() == id
                } else {
                    c.st.borrow().track_id.as_deref() == Some(id.as_str())
                };
                if same {
                    if let Some(ui) = w.upgrade() {
                        let app = ui.global::<App>();
                        if app.get_fullscreen() {
                            app.set_cover_big(img.clone());
                        }
                    }
                }
            })
        });
    }

    /// Показать загруженный текст (или «текста нет»).
    fn apply_lyrics(self: &Rc<Self>, lyrics: Option<crate::api::Lyrics>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_lyrics_loading(false);
        let (lines, writers, source, synced) = match lyrics {
            Some(l) if !l.synced.is_empty() => (l.synced, l.writers, l.source, true),
            Some(l) => (
                l.text.iter().map(|s| crate::api::SyncLine { from: -1.0, to: None, text: s.clone() }).collect(),
                l.writers,
                l.source,
                false,
            ),
            None => (Vec::new(), String::new(), String::new(), false),
        };
        app.set_lyrics_writers(writers.into());
        app.set_lyrics_source(source.into());
        app.set_lyrics(ModelRc::from(Rc::new(VecModel::from(
            lines.iter().map(|l| LyricLine { text: l.text.clone().into(), time: l.from }).collect::<Vec<_>>(),
        ))));
        {
            let mut st = self.st.borrow_mut();
            st.lyrics = lines;
            st.lyrics_static = !synced;
            st.lyric_target = -1;
        }
        app.set_lyrics_scrolled(!synced);
        app.set_lyrics_epoch(app.get_lyrics_epoch() + 1);
        self.update_lyric_current(self.player.state().position);
    }

    /// Текст песни грузится, только когда его показывают.
    fn sync_lyrics(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if !app.get_fullscreen() || app.get_fs_mode() != 2 {
            return;
        }
        // Пульт Станции активен: текст — для трека колонки (метаданные из api.tracks).
        let track = if app.get_station_active() {
            self.st.borrow().station_track.clone()
        } else {
            self.player.state().track
        };
        let Some(t) = track else { return };
        let key = format!("lyrics:{}", t.id);
        if t.id.starts_with("sc:") || t.id.starts_with("yt:") || t.id.starts_with("vk:") {
            if self.st.borrow().lyrics_for.as_deref() == Some(key.as_str()) {
                return;
            }
            self.st.borrow_mut().lyrics_for = Some(key);
            app.set_lyrics_loading(true);
            let weak = self.ui.clone();
            let id = t.id.clone();
            crate::net::background(move || {
                let started = std::time::Instant::now();
                let found = crate::anticensor::public_lyrics_any(&t);
                match &found {
                    Some(l) => {
                        let _ = crate::config::log(format!(
                            "Текст {}: источник {} ({} строк, {} мс)",
                            t.id,
                            l.source,
                            l.synced.len() + l.text.len(),
                            started.elapsed().as_millis()
                        ));
                    }
                    None => {
                        let _ = crate::config::log(format!("Текст {}: не найден ({} мс)", t.id, started.elapsed().as_millis()));
                    }
                }
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    with_ctx(|c| {
                        if c.st.borrow().lyrics_track.as_deref() == Some(id.as_str()) {
                            c.apply_lyrics(found);
                        }
                    });
                    drop(ui);
                });
            });
            return;
        }
        let Some(net) = self.st.borrow().net.clone() else {
            app.set_lyrics_loading(false);
            return;
        };
        match net.get_with_track(&key, Some(&t)) {
            None => app.set_lyrics_loading(true),
            Some(res) => {
                if self.st.borrow().lyrics_for.as_deref() == Some(key.as_str()) {
                    return;
                }
                self.st.borrow_mut().lyrics_for = Some(key);
                let lyrics = match res.as_deref() {
                    Ok(Data::Lyrics(l)) => Some(l.clone()),
                    _ => None,
                };
                self.apply_lyrics(lyrics);
            }
        }
    }

    fn catalog_changed(self: &Rc<Self>) {
        if let Some(t) = self.player.state().track {
            self.ui().global::<App>().set_has_lyrics(crate::anticensor::has_lyrics(&t));
        }
        self.reset_lyrics();
        self.sync_lyrics();
        self.refresh();
    }

    fn reset_lyrics(&self) {
        {
            let mut st = self.st.borrow_mut();
            st.lyrics_for = None;
            st.lyrics.clear();
            st.lyrics_static = false;
            st.lyric_target = -1;
            st.lyrics_wheel_timer = None;
        }
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_lyrics(ModelRc::default());
        app.set_lyric_current(-1);
        app.set_lyric_target(-1);
        app.set_lyrics_scrolled(false);
        app.set_lyrics_loading(false);
        app.set_lyrics_writers(SharedString::new());
        app.set_lyrics_source(SharedString::new());
        app.set_lyrics_epoch(app.get_lyrics_epoch() + 1);
    }

    /// Стадия и текущая строка, как у SyncLyricsScroller: до первой строки — точки,
    /// за 3 с до неё — отсчёт, после конца последней — финал.
    fn update_lyric_current(&self, pos: f32) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let mut st = self.st.borrow_mut();
        if st.lyrics_static || st.lyrics.is_empty() {
            app.set_lyric_state(2);
            app.set_lyric_current(-1);
            return;
        }
        let start = st.lyrics[0].from;
        let end = st.lyrics.last().and_then(|l| l.to);
        let state = if start >= 3.0 && start - pos > 0.0 && start - pos <= 3.0 {
            1
        } else if start > 0.0 && start > pos {
            0
        } else if end.is_some_and(|e| pos > e) {
            3
        } else {
            2
        };
        let active = if (start > 0.0 && pos < start) || end.is_some_and(|e| pos > e) {
            None
        } else {
            st.lyrics.iter().position(|l| pos >= l.from && l.to.is_none_or(|to| to >= pos))
        };
        if let Some(i) = active {
            st.lyric_target = i as i32;
        }
        if state != 2 {
            st.lyric_target = -1;
        }
        app.set_lyric_state(state);
        app.set_lyric_counter(if state == 1 { (start - pos).ceil() as i32 } else { 0 });
        app.set_lyric_current(active.map(|i| i as i32).unwrap_or(-1));
        app.set_lyric_target(st.lyric_target);
    }

    /// Колесо над текстом: все строки видны и кликабельны, через 3 с без прокрутки — обратно.
    fn lyrics_wheel(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_lyrics_upper(false);
        app.set_lyrics_scrolled(true);
        if self.st.borrow().lyrics_static {
            return;
        }
        let w = self.ui.clone();
        let t = Timer::default();
        t.start(TimerMode::SingleShot, Duration::from_secs(3), move || {
            if let Some(ui) = w.upgrade() {
                ui.global::<App>().set_lyrics_scrolled(false);
            }
        });
        self.st.borrow_mut().lyrics_wheel_timer = Some(t);
    }

    /// Мышь двигалась: на 3 с видны строки выше текущей.
    fn lyrics_mouse(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_lyrics_scrolled() {
            return;
        }
        app.set_lyrics_upper(true);
        if let Some(t) = &self.st.borrow().lyrics_mouse_timer {
            t.restart();
            return;
        }
        let w = self.ui.clone();
        let t = Timer::default();
        t.start(TimerMode::SingleShot, Duration::from_secs(3), move || {
            if let Some(ui) = w.upgrade() {
                ui.global::<App>().set_lyrics_upper(false);
            }
        });
        self.st.borrow_mut().lyrics_mouse_timer = Some(t);
    }

    fn sync_likes(&self, app: &App) {
        let likes = self.player.liked_ids();
        self.tracks.update_likes(&likes);
        let tracks = |model: ModelRc<TrackItem>| sync_rows(&model, &likes, |r| r);
        let chart = |model: ModelRc<ChartRow>| sync_rows(&model, &likes, |r| &mut r.item);
        for m in [app.get_queue(), app.get_likes_preview(), app.get_ar_popular(), app.get_sr_tracks()] { tracks(m); }
        chart(app.get_chart_rows());
        chart(app.get_search_chart());
        sync_rows(&app.get_hist_rows(), &likes, |r| &mut r.item);
        for block in app.get_landing_blocks().iter() {
            tracks(block.tracks);
            chart(block.chart);
        }
    }

    fn sync_queue(self: &Rc<Self>, s: &crate::player::Shared) {
        if self.st.borrow().queue_snapshot.as_ref().is_some_and(|(tracks, source)| {
            Arc::ptr_eq(tracks, &s.upcoming) && *source == s.source
        }) { return; }
        self.st.borrow_mut().queue_snapshot = Some((s.upcoming.clone(), s.source.clone()));
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_queue(self.track_model(&s.upcoming));
        let (header, title) = match &s.source {
            Source::Wave => (String::new(), "Моя волна".to_string()),
            Source::Seed { header, title, .. } => (header.clone(), title.clone()),
            Source::Wheel { title, .. } | Source::SharedWave { title, .. } => (String::new(), title.clone()),
            Source::List { kind, title, .. } => (
                match kind {
                    ListKind::Album => "альбом",
                    ListKind::Artist => "исполнитель",
                    _ => "плейлист",
                }
                .to_string(),
                title.clone(),
            ),
        };
        app.set_queue_header(header.into());
        app.set_queue_title(title.into());
    }

    /// Пятно и фон волны: в паузе — исходная картинка и чёрный фон, во время игры — цвета трека.
    fn sync_vibe(self: &Rc<Self>, playing: bool, color: Option<[u8; 3]>) {
        let key = (playing, if playing { color } else { None });
        if self.st.borrow().vibe_key == Some(key) {
            return;
        }
        self.st.borrow_mut().vibe_key = Some(key);
        let ui = self.ui();
        let app = ui.global::<App>();
        let bucket = vibe_bucket(color);
        let stops: Vec<Color> = if playing {
            bucket.4.iter().map(|c| rgb(*c)).collect()
        } else {
            vec![Color::from_rgb_u8(0, 0, 0); 16]
        };
        app.set_vibe_edge(stops[11]);
        app.set_vibe_stops(ModelRc::from(Rc::new(VecModel::from(stops))));
        let Some(src) = self.st.borrow().blob_src.clone() else {
            if std::mem::replace(&mut self.st.borrow_mut().blob_requested, true) {
                return;
            }
            let w = self.ui.clone();
            self.images.get(BLOB_URL, 400, move |img| {
                with_ctx(|c| {
                    c.st.borrow_mut().blob_src = img.to_rgba8();
                    c.st.borrow_mut().vibe_key = None;
                    if let Some(ui) = w.upgrade() {
                        ui.global::<App>().set_blob(img.clone());
                    }
                    let s = c.player.state();
                    let color = s.track.as_ref().and_then(|t| t.color);
                    let playing = s.playing && c.st.borrow().started;
                    c.sync_vibe(playing, color);
                })
            });
            return;
        };
        if playing {
            app.set_blob(recolor(&src, bucket.4[2]));
        } else {
            app.set_blob(Image::from_rgba8(src));
        }
    }

    // ---------- настройки звука ----------

    fn apply_eq(&self) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let st = self.st.borrow();
        let c = &st.cfg;
        self.player.eq.set(c.eq_on, c.eq_preamp, &c.eq_gains, &c.eq_frequencies, &c.eq_q);
        app.set_eq_on(c.eq_on);
        app.set_eq_preamp(c.eq_preamp);
        app.set_eq_preset(c.eq_preset.min(crate::eq::PRESETS.len() - 1) as i32);
        let update = |model: ModelRc<f32>, values: &[f32]| {
            if let Some(rows) = model.as_any().downcast_ref::<VecModel<f32>>().filter(|m| m.row_count() == values.len()) {
                for (i, &value) in values.iter().enumerate() {
                    if rows.row_data(i) != Some(value) { rows.set_row_data(i, value); }
                }
                model
            } else {
                ModelRc::from(Rc::new(VecModel::from(values.to_vec())))
            }
        };
        app.set_eq_gains(update(app.get_eq_gains(), &c.eq_gains));
        app.set_eq_frequencies(update(app.get_eq_frequencies(), &c.eq_frequencies));
        app.set_eq_q(update(app.get_eq_q(), &c.eq_q));
        app.set_quality(c.quality as i32);
        crate::api::QUALITY.store(c.quality, std::sync::atomic::Ordering::Relaxed);
        self.eq_save.start(TimerMode::SingleShot, Duration::from_millis(300), || with_ctx(|ctx| ctx.st.borrow().cfg.save()));
    }
}

impl Ctx {
    /// Где мы сейчас: страница и её ключ — для истории переходов.
    fn here(&self) -> (Page, Option<String>) {
        let st = self.st.borrow();
        match self.ui().global::<App>().get_page() {
            Page::Artist => (Page::Artist, st.artist_key.clone()),
            Page::List => (Page::List, st.list_key.clone()),
            Page::Grid => (Page::Grid, st.grid_key.clone()),
            Page::ScArtist => (Page::ScArtist, st.sc_artist_id.clone()),
            Page::ScPlaylist => (Page::ScPlaylist, st.sc_playlist_id.clone()),
            p => (p, None),
        }
    }

    fn go_back(self: &Rc<Self>) {
        let Some(prev) = self.st.borrow_mut().history.pop() else { return };
        let cur = self.here();
        self.st.borrow_mut().forward.push(cur);
        self.navigate(prev.0, prev.1, false);
    }

    fn go_forward(self: &Rc<Self>) {
        let Some(next) = self.st.borrow_mut().forward.pop() else { return };
        let cur = self.here();
        self.st.borrow_mut().history.push(cur);
        self.navigate(next.0, next.1, false);
    }

    /// Ушли со страницы: отдать её модели и обложки. Данные остаются в кэше сети,
    /// при возврате страница собирается заново.
    fn release_page(&self, page: Page) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let mut st = self.st.borrow_mut();
        match page {
            Page::List => {
                st.list_shown = None;
                app.set_familiar_albums(ModelRc::default());
                drop(st);
                self.tracks.clear();
                app.set_list_cover(Image::default());
                app.set_list_artist_cover(Image::default());
            }
            Page::Artist => {
                st.artist_shown = None;
                drop(st);
                app.set_ar_cover(Image::default());
                app.set_ar_popular(ModelRc::default());
                for f in [App::set_ar_release, App::set_ar_studio, App::set_ar_albums, App::set_ar_playlists, App::set_ar_compilations, App::set_ar_similar] {
                    f(&app, ModelRc::default());
                }
            }
            Page::Search => {
                st.search_shown = None;
                st.results_shown = None;
                drop(st);
                for f in [App::set_search_mixes, App::set_search_missed, App::set_search_newpl, App::set_search_history, App::set_sr_artists, App::set_sr_albums, App::set_sr_playlists] {
                    f(&app, ModelRc::default());
                }
                app.set_search_chart(ModelRc::default());
                app.set_sr_tracks(ModelRc::default());
            }
            Page::Collection => {
                st.coll_shown = None;
                drop(st);
                app.set_likes_cover(Image::default());
                app.set_likes_preview(ModelRc::default());
                app.set_top_artists(ModelRc::default());
                app.set_playlists(ModelRc::default());
                app.set_albums(ModelRc::default());
            }
            Page::Trends | Page::Concerts | Page::Nonmusic => {
                drop(st);
                self.release_landing();
            }
            Page::Chart => {
                drop(st);
                self.release_chart();
            }
            Page::History => {
                drop(st);
                self.release_history();
            }
            Page::Grid => {
                st.grid.clear();
                st.cards.remove("grid");
                drop(st);
                app.set_grid_cards(ModelRc::default());
                app.set_grid_tabs(ModelRc::default());
            }
            Page::Artists => {
                drop(st);
                app.set_top_artists(ModelRc::default());
                app.set_my_artists(ModelRc::default());
            }
            _ => {}
        }
        self.images.trim();
        if self.lite.get() {
            sys::release_memory();
        }
    }

    fn like(self: &Rc<Self>, t: Track) {
        // SoundCloud, YouTube Music и ВКонтакте лайкаются своими API, не Яндексом.
        if t.id.starts_with("sc:") || t.id.starts_with("yt:") || t.id.starts_with("vk:") {
            self.sc_toggle_like(t);
            return;
        }
        #[cfg(any(windows, target_os = "macos"))]
        if !self.player.is_liked(&t.id) && self.st.borrow().track_id.as_deref() == Some(t.id.as_str()) {
            self.wave_visual.like();
        }
        self.player.send(Cmd::LikeTrack(t));
    }

    /// Клик по исполнителю трека SoundCloud/YouTube: `sc:` → страница SC, `yt:` с каналом
    /// `UC…` → карточка канала в списке SC. Для треков Яндекса возвращает false.
    fn open_sc_artist_ref(self: &Rc<Self>, track_id: &str, artist_id: &str, artist_name: &str) -> bool {
        let sc = track_id.starts_with("sc:");
        let yt = track_id.starts_with("yt:");
        let vk = track_id.starts_with("vk:");
        if !sc && !yt && !vk {
            return false;
        }
        let id = artist_id.strip_prefix("sc:").or_else(|| artist_id.strip_prefix("yt:")).or_else(|| artist_id.strip_prefix("vk:")).unwrap_or(artist_id).trim();
        if id.is_empty() {
            return true;
        }
        if yt && !id.starts_with("UC") {
            return true;
        }
        self.ui().global::<App>().set_fullscreen(false);
        if vk {
            // Карточка исполнителя ВКонтакте в том же общем экране ScArtistPage.
            // Имя везём в ключе: у «артист-сущностей» ВК (id вида 1764070356318018331) аудио
            // по owner_id недоступно, треки ищем по имени и фильтруем по id.
            let name = artist_name.trim();
            let key = if name.is_empty() { format!("vk:{id}") } else { format!("vk:{id}|{name}") };
            self.navigate(Page::ScArtist, Some(key), true);
        } else if sc {
            self.navigate(Page::ScArtist, Some(id.to_string()), true);
        } else {
            self.navigate(Page::ScPlaylist, Some(format!("ytartist:{id}")), true);
        }
        true
    }

    fn like_notice(self: &Rc<Self>, t: &Track, now: bool) {
        let msg = if now {
            format!("Трек «{}» добавлен в плейлист «Мне нравится»", t.title)
        } else {
            format!("Трек «{}» удален из плейлиста «Мне нравится»", t.title)
        };
        self.toast(msg);
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_toast_cover(Image::default());
        app.set_toast_has_cover(true);
        let size = self.size_for(40.0);
        if let Some(url) = t.cover_url(size) {
            let w = self.ui.clone();
            self.images.get(&url, size, move |img| {
                if let Some(ui) = w.upgrade() {
                    ui.global::<App>().set_toast_cover(img.clone());
                }
            });
        }
    }

    /// Трек из строки списка: `block` говорит, из какого.
    fn row_track(&self, block: &str, i: usize) -> Option<Track> {
        match block {
            "list" => self.view_track(i),
            "ar-popular" => self.st.borrow().artist_tracks.get(i).cloned(),
            "chart" => self.st.borrow().chart.get(i).cloned(),
            "results" => self.st.borrow().results.get(i).cloned(),
            "history" => self.history_track(i),
            "sc-tracks" => self.st.borrow().sc_tracks.get(i).cloned(),
            "sc-list" => self.st.borrow().sc_list_tracks.get(i).cloned(),
            "likes-preview" => {
                let data = self.collection()?;
                let Data::Collection(c) = &*data else { return None };
                c.likes_preview.get(i).cloned()
            }
            _ => self.landing_track(block, i),
        }
    }

    fn play_trailer(self: &Rc<Self>, path: String) {
        let Some(net) = self.st.borrow().net.clone() else { return };
        let api = net.api.clone();
        let player = self.player.clone();
        let request = player.select();
        crate::net::background(move || {
            let res = api.trailer(&path);
            if !player.selected(request) { return; }
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| match res {
                    _ if !c.player.selected(request) => (),
                    Ok((title, tracks)) => {
                        c.st.borrow_mut().trailer = Some(Trailer {
                            ids: tracks.iter().map(|t| t.id.clone()).collect(),
                            seeked: None,
                            start: 0.0,
                            seek_at: None,
                            done: None,
                            began: false,
                        });
                        c.player.send(Cmd::PlayList {
                            source: Source::List { kind: ListKind::Tracks, id: format!("trailer:{path}"), title },
                            tracks: tracks.into(),
                            start: 0,
                            selected: false,
                            after: After::Wave(Source::Wave),
                        });
                        c.start();
                    }
                    Err(e) => c.toast(format!("Трейлер недоступен: {e}")),
                })
            });
        });
    }

    /// Трейлер: перемотать на середину, через 12,5 с — следующий, после последнего — пауза.
    fn sync_trailer(self: &Rc<Self>, s: &crate::player::Shared) {
        let Some((ids, seeked, start, seek_at, done, began)) =
            self.st.borrow().trailer.as_ref().map(|t| (t.ids.clone(), t.seeked.clone(), t.start, t.seek_at, t.done.clone(), t.began))
        else {
            return;
        };
        let Some(t) = &s.track else { return };
        let Some(at) = ids.iter().position(|i| *i == t.id) else {
            if began {
                self.st.borrow_mut().trailer = None;
            }
            return;
        };
        if !began {
            if let Some(tr) = self.st.borrow_mut().trailer.as_mut() {
                tr.began = true;
            }
        }
        // Позиция пошла — аудио загружено, перемотка дойдёт до плеера.
        if s.loading || s.duration <= 0.0 || s.position <= 0.0 || done.as_deref() == Some(t.id.as_str()) {
            return;
        }
        if seeked.as_deref() != Some(t.id.as_str()) {
            let from = (s.duration * 0.33).min((s.duration - TRAILER_PART - 1.0).max(0.0));
            self.player.send(Cmd::Seek(from));
            if let Some(tr) = self.st.borrow_mut().trailer.as_mut() {
                tr.seeked = Some(t.id.clone());
                tr.start = from;
                tr.seek_at = Some(Instant::now());
            }
            return;
        }
        // Перемотка не сработала (или ещё не дошла) — отсчёт от фактической позиции.
        if s.position + 3.0 < start && seek_at.is_some_and(|a| a.elapsed() > Duration::from_millis(1500)) {
            if let Some(tr) = self.st.borrow_mut().trailer.as_mut() {
                tr.start = s.position;
            }
            return;
        }
        if s.position + 3.0 < start {
            return;
        }
        if s.position >= start + TRAILER_PART {
            if let Some(tr) = self.st.borrow_mut().trailer.as_mut() {
                tr.done = Some(t.id.clone());
            }
            if at + 1 >= ids.len() {
                self.st.borrow_mut().trailer = None;
                if s.playing {
                    self.player.send(Cmd::PlayPause);
                }
            } else {
                self.player.send(Cmd::Next);
            }
        }
    }

    /// Скачать список в «Музыка/Яндекс Музыка/<название>», по одному треку, с прогрессом.
    fn download_tracks(self: &Rc<Self>, folder: String, tracks: Vec<Track>) {
        if tracks.is_empty() {
            return;
        }
        if self.st.borrow().downloading {
            self.toast("Скачивание уже идёт");
            return;
        }
        let Some(net) = self.st.borrow().net.clone() else { return };
        self.st.borrow_mut().downloading = true;
        self.toast(format!("Скачиваем {}", tracks_word(tracks.len() as u64)));
        let api = net.api.clone();
        let dir = music_dir(&self.st.borrow().cfg).join(file_name(&folder));
        let flac = self.st.borrow().cfg.download_flac;
        let playing = self.player.current_audio();
        let player = self.player.clone();
        std::thread::spawn(move || {
            let total = tracks.len();
            let (mut ok, mut failed) = (0, 0);
            for (i, t) in tracks.iter().enumerate() {
                let audio = playing.as_ref().filter(|(id, _)| id == &t.id).map(|(_, buf)| buf.clone())
                    .or_else(|| player.current_audio().filter(|(id, _)| id == &t.id).map(|(_, buf)| buf));
                if audio.is_none() && !t.catalog_only && !crate::anticensor::has_recording(&t.id) && saved_already(&dir, t, flac) {
                    ok += 1;
                    continue;
                }
                match save_track(&api, &dir, t, flac, audio, crate::anticensor::enabled()) {
                    Ok(_) => ok += 1,
                    Err(e) => {
                        failed += 1;
                        log(format!("скачивание {}: {e}", t.id));
                    }
                }
                if (i + 1) % 10 == 0 && i + 1 < total {
                    net.say(format!("Скачано {} из {total}", i + 1));
                }
            }
            net.say(if failed == 0 {
                format!("Скачано {ok} из {total}: {}", dir.display())
            } else {
                format!("Скачано {ok} из {total}, не удалось {failed}: {}", dir.display())
            });
            let _ = slint::invoke_from_event_loop(|| with_ctx(|c| c.st.borrow_mut().downloading = false));
        });
    }
}

fn music_dir(cfg: &Config) -> std::path::PathBuf {
    if !cfg.download_dir.is_empty() {
        return cfg.download_dir.clone().into();
    }
    sys::music_dir().join("Яндекс Музыка")
}

/// Расширение по первым байтам: mp3, AAC (ADTS), MP4 или FLAC.
fn audio_ext(b: &[u8]) -> &'static str {
    match b {
        [b'I', b'D', b'3', ..] => "mp3",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => "m4a",
        [b'f', b'L', b'a', b'C', ..] => "flac",
        [b'O', b'g', b'g', b'S', ..] => "ogg",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'A', b'V', b'E', ..] => "wav",
        [0xFF, x, ..] if x & 0xF6 == 0xF0 => "aac",
        _ => "mp3",
    }
}

fn track_file_stem(t: &Track) -> String {
    let version = if t.version.is_empty() { String::new() } else { format!(" ({})", t.version) };
    let mut name = file_name_max(&format!("{} — {}{version}", t.artists, t.title), 120);
    let id = file_name_max(&t.id, 32);
    let suffix = format!(" [{id}]");
    while name.len() + suffix.len() + " (без цензуры).flac".len() > 255 {
        name.pop();
    }
    name + &suffix
}

/// Трек уже скачан: готовый файл (не `.part`) с ненулевым размером.
fn saved_already(dir: &std::path::Path, t: &Track, flac: bool) -> bool {
    let stem = track_file_stem(t);
    ["flac", "mp3", "m4a", "aac", "wav", "ogg"]
        .iter().take(if flac { 1 } else { 6 })
        .any(|e| std::fs::metadata(dir.join(format!("{stem}.{e}"))).is_ok_and(|m| m.len() > 0))
}

fn save_buffer(buf: &Arc<crate::stream::Buf>, dir: &std::path::Path, stem: &str) -> Result<std::path::PathBuf, String> {
    use std::io::{Read, Write};
    let mut reader = buf.reader();
    let mut head = [0; 16];
    reader.read_exact(&mut head).map_err(|e| e.to_string())?;
    let suffix = if buf.replacement { " (без цензуры)" } else { "" };
    let path = dir.join(format!("{stem}{suffix}.{}", audio_ext(&head)));
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    file.write_all(&head).and_then(|_| std::io::copy(&mut reader, &mut file))
        .and_then(|_| file.as_file().sync_all()).map_err(|e| e.to_string())?;
    file.persist(&path).map_err(|e| e.to_string())?;
    Ok(path)
}

fn reusable_audio(buf: &Arc<crate::stream::Buf>, flac: bool, catalog_only: bool) -> bool {
    use std::io::Read;
    let mut header = [0; 4];
    !flac || catalog_only || (buf.reader().read_exact(&mut header).is_ok() && &header == b"fLaC")
}

#[test]
fn lossy_stream_does_not_override_lossless_download() {
    let buf = crate::stream::Buf::completed_bytes(b"ID3_sample_bytes_123".to_vec());
    assert!(!reusable_audio(&buf, true, false));
    assert!(reusable_audio(&buf, true, true));
    assert!(reusable_audio(&buf, false, false));
}

/// Скачать трек: сначала в `.part`, теги — в mp3 и FLAC, и только после этого переименовать в
/// готовое имя. Обрыв оставит лишь `.part`, который следующая попытка перезапишет.
fn save_track(api: &Api, dir: &std::path::Path, t: &Track, flac: bool, audio: Option<Arc<crate::stream::Buf>>, enabled: bool) -> Result<std::path::PathBuf, String> {
    // shortcut: SoundCloud не скачивается — у него fMP4 без тегов; добавить, если попросят.
    if t.id.starts_with("sc:") {
        return Err("треки SoundCloud пока не скачиваются".into());
    }
    if t.id.starts_with("vk:") {
        return Err("треки ВКонтакте пока не скачиваются".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let stem = track_file_stem(t);
    let audio = audio.filter(|b| !b.replacement || enabled).or_else(|| {
        if !enabled { return None; }
        crate::anticensor::replacement_audio(&t.id, Duration::from_secs(2)).map(|(buf, _)| buf)
    });
    if let Some(buf) = audio.as_ref() {
        if reusable_audio(buf, flac, t.catalog_only) { return save_buffer(buf, dir, &stem); }
    }
    if t.catalog_only { return Err("Запись недоступна в каталоге".into()); }
    let parts = tempfile::tempdir_in(dir).map_err(|e| e.to_string())?;
    let part = parts.path().join("audio");
    let mut last = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(2 * attempt));
        }
        let url = if flac {
            match api.flac_url(&t.id) {
                Ok(Some(url)) => Ok(url),
                Ok(None) => match audio.as_ref() {
                    Some(buf) => return save_buffer(buf, dir, &stem),
                    None => api.stream_url(&t.id),
                },
                Err(e) => Err(e),
            }
        } else { api.stream_url(&t.id) };
        match url.and_then(|u| api.download_to(&u, &part)) {
            Ok(n) if n > 0 => {
                last.clear();
                break;
            }
            Ok(_) => last = "пустой файл".into(),
            Err(e) => last = e,
        }
    }
    if !last.is_empty() {
        let _ = std::fs::remove_file(&part);
        return Err(last);
    }
    let finish = || -> Result<std::path::PathBuf, String> {
        let mut head = [0u8; 16];
        {
            use std::io::Read as _;
            let mut f = std::fs::File::open(&part).map_err(|e| e.to_string())?;
            let n = f.read(&mut head).map_err(|e| e.to_string())?;
            if n < head.len() {
                return Err("файл слишком короткий".into());
            }
        }
        let ext = audio_ext(&head);
        let path = dir.join(format!("{stem}.{ext}"));
        let remux = flac && ext == "m4a";
        let title = if t.version.is_empty() { t.title.clone() } else { format!("{} ({})", t.title, t.version) };
        let cover = if ext == "mp3" || remux { t.cover_url(400).and_then(|u| api.fetch_bytes(&u).ok()) } else { None };
        let tags = crate::tags::Tags { title: &title, artist: &t.artists, album: &t.album_title, year: t.year, track: t.position, cover: cover.as_deref() };
        if remux {
            let path = dir.join(format!("{stem}.flac"));
            let tmp = parts.path().join("audio.flac");
            match crate::flac::from_mp4(&part, &tmp, crate::tags::flac_blocks(&tags)) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&part);
                    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
                    return Ok(path);
                }
                // Не разобрали MP4 — сохраним как .m4a, FLAC в нём тоже играется.
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    log(format!("flac {}: {e}", t.id));
                }
            }
        }
        if ext == "mp3" {
            let tag = crate::tags::id3(&tags);
            let tagged = parts.path().join("tagged.mp3");
            {
                use std::io::{Read as _, Seek as _, Write as _};
                let mut src = std::fs::File::open(&part).map_err(|e| e.to_string())?;
                let mut probe = vec![0u8; 10];
                let _ = src.read(&mut probe);
                let skip = crate::tags::existing_id3_len(&probe) as u64;
                src.seek(std::io::SeekFrom::Start(skip)).map_err(|e| e.to_string())?;
                let mut out = std::fs::File::create(&tagged).map_err(|e| e.to_string())?;
                out.write_all(&tag).map_err(|e| e.to_string())?;
                std::io::copy(&mut src, &mut out).map_err(|e| e.to_string())?;
                out.sync_all().map_err(|e| e.to_string())?;
            }
            let _ = std::fs::remove_file(&part);
            std::fs::rename(&tagged, &path).map_err(|e| e.to_string())?;
        } else {
            std::fs::rename(&part, &path).map_err(|e| e.to_string())?;
        }
        Ok(path)
    };
    finish().inspect_err(|_| {
        let _ = std::fs::remove_file(&part);
    })
}

#[test]
fn downloads_distinguish_versions_ids_and_quality() {
    let dir = tempfile::tempdir().unwrap();
    let mut track = crate::api::parse_track(&serde_json::json!({"id":4,"title":"Песня"})).unwrap();
    let name = track_file_stem(&track);
    std::fs::write(dir.path().join(format!("{name}.mp3")), b"mp3").unwrap();
    assert!(saved_already(dir.path(), &track, false));
    assert!(!saved_already(dir.path(), &track, true));
    track.version = "Live".into();
    assert_ne!(name, track_file_stem(&track));
    track.title = "🎵".repeat(150);
    let first = track_file_stem(&track);
    assert!(first.len() + " (без цензуры).flac".len() <= 255);
    track.id = "5".into();
    assert_ne!(first, track_file_stem(&track));
}

#[cfg(test)]
#[test]
fn download_uses_the_playing_bytes_without_resolving_the_track_again() {
    let dir = tempfile::tempdir().unwrap();
    let track = crate::api::parse_track(&serde_json::json!({"id":142464338,"title":"test"})).unwrap();
    let bytes = b"fLaC1234567890123456789";
    for replacement in [false, true] {
        let mut buf = crate::stream::Buf::completed_bytes(bytes.to_vec());
        Arc::get_mut(&mut buf).unwrap().replacement = replacement;
        let path = save_track(&Api::new(""), dir.path(), &track, true, Some(buf), true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(path.to_string_lossy().contains("(без цензуры)"), replacement);
        assert_eq!(path.extension().unwrap(), "flac");
    }
}

#[cfg(test)]
#[test]
#[ignore = "downloads one public catalog recording"]
fn saved_catalog_audio_matches_the_complete_playback_stream() {
    use sha2::{Digest, Sha256};
    let (buf, _decoder) = crate::anticensor::replacement_audio("25168291", Duration::from_secs(8)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let track = crate::api::parse_track(&serde_json::json!({"id":25168291,"title":"audio"})).unwrap();
    let path = save_track(&Api::new(""), dir.path(), &track, false, Some(buf.clone()), true).unwrap();
    let mut played = Sha256::new();
    let size = std::io::copy(&mut buf.reader(), &mut played).unwrap();
    let mut saved = Sha256::new();
    assert_eq!(std::io::copy(&mut std::fs::File::open(path).unwrap(), &mut saved).unwrap(), size);
    assert!(size > 65536 && buf.complete());
    assert_eq!(saved.finalize(), played.finalize());
}

/// Колбэки новых экранов: поиск, исполнитель, полноэкранный плеер, меню, настройки звука.
fn register_extra(app: &App) {
    app.on_set_crossfade_seconds(|seconds| with_ctx(|ctx| {
        let mut st = ctx.st.borrow_mut();
        let seconds = seconds.clamp(1, 24) as u8;
        st.cfg.crossfade_seconds = seconds;
        ctx.ui().global::<App>().set_crossfade_seconds(i32::from(seconds));
        if st.cfg.crossfade { ctx.player.send(Cmd::Crossfade(seconds)); }
        st.cfg.save();
    }));
    app.on_quick_toggle(|| with_ctx(|c| c.quick_toggle()));
    app.on_quick_edited(|text| with_ctx(|c| c.quick_edited(&text)));
    app.on_quick_pick(|i, next| with_ctx(|c| c.quick_pick(i, next)));
    app.on_open_fullscreen(|m| with_ctx(|c| c.open_fullscreen(m)));
    app.on_fs_controls_activity(|| with_ctx(|c| c.fs_controls_touch()));
    app.on_open_track_menu(|x, y| with_ctx(|c| c.open_track_menu(x, y)));
    app.on_open_list_menu(|x, y| with_ctx(|c| c.open_list_menu(x, y)));
    app.on_row_menu(|block, i, x, y| {
        with_ctx(|c| {
            if let Some(t) = c.row_track(&block, i.max(0) as usize) {
                c.open_menu_for(t, x, y, true);
            }
        })
    });
    app.on_list_pin(|| {
        with_ctx(|c| {
            if let Some(t) = c.list_target() {
                c.toggle_pin(t);
            }
        })
    });
    app.on_list_like(|| with_ctx(|c| c.list_like()));
    app.on_list_save_title(|t| with_ctx(|c| c.list_save("name", t.to_string())));
    app.on_list_save_desc(|t| with_ctx(|c| c.list_save("description", t.to_string())));
    app.on_list_change_cover(|| with_ctx(|c| c.list_change_cover()));
    app.on_list_remove_track(|i| with_ctx(|c| c.list_remove_track(i.max(0) as usize)));
    app.on_account_action(|id| with_ctx(|c| c.account_action(&id)));
    app.on_setting(|id| with_ctx(|c| c.setting(&id)));
    app.on_station_discover(|| with_ctx(|c| c.station_discover()));
    app.on_station_connect(|id| with_ctx(|c| c.station_connect(&id)));
    app.on_station_disconnect(|| with_ctx(|c| c.station_disconnect()));
    app.on_station_return(|| with_ctx(|c| c.station_return()));
    app.on_station_switch(|| with_ctx(|c| c.station_switch()));
    app.on_open_grid(|block, title| {
        with_ctx(|c| {
            // Полки исполнителя запоминают его id: страница должна открываться и из истории.
            let key = match c.current_artist() {
                Some((id, _)) if block.starts_with("ar-") => format!("{block}:{id}"),
                _ => block.to_string(),
            };
            c.st.borrow_mut().grid_titles.insert(key.clone(), title.to_string());
            c.navigate(Page::Grid, Some(key), true);
        })
    });
    app.on_select_grid_tab(|i| {
        with_ctx(|c| {
            c.st.borrow_mut().grid_tab = i.max(0) as usize;
            c.show_grid_tab();
        })
    });
    app.on_open_cover(|what| {
        with_ctx(|c| {
            let uri = match what.as_str() {
                "artist" => c.st.borrow().artist_shown.clone().and_then(|d| match &*d {
                    Data::Artist(a) => a.cover.clone(),
                    _ => None,
                }),
                _ => c.list().and_then(|d| match &*d {
                    Data::List(l) => l.covers.first().cloned(),
                    _ => None,
                }),
            };
            let Some(uri) = uri else { return };
            let ui = c.ui();
            let app = ui.global::<App>();
            app.set_cover_view(Image::default());
            app.set_cover_open(true);
            let size = c.size_for(600.0);
            let w = c.ui.clone();
            c.images.get(&crate::api::pic(&uri, size), size, move |img| {
                if let Some(ui) = w.upgrade() {
                    ui.global::<App>().set_cover_view(img.clone());
                }
            });
        })
    });
    app.on_toggle_navbar(|| {
        with_ctx(|c| {
            let ui = c.ui();
            let app = ui.global::<App>();
            let v = !app.get_nav_collapsed();
            app.set_nav_collapsed(v);
            let mut st = c.st.borrow_mut();
            st.cfg.navbar_collapsed = v;
            st.cfg.save();
        })
    });
    app.on_menu_action(|id| with_ctx(|c| c.menu_action(&id)));
    app.on_login_start(|| with_ctx(|c| c.login_or_retry()));
    app.on_login_choose(|svc| with_ctx(|c| c.login_choose(svc)));
    app.on_login_skip(|| with_ctx(|c| c.login_skip()));
    app.on_list_open_artist(|i| {
        with_ctx(|c| {
            let Some(data) = c.list() else { return };
            let Data::List(l) = &*data else { return };
            let id = l.album.as_ref().and_then(|a| a.artist_list.get(i.max(0) as usize)).map(|a| a.id.clone());
            if let Some(id) = id {
                c.navigate(Page::Artist, Some(format!("artist:{id}")), true);
            }
        })
    });
    app.on_login_open(|| sys::open_url("https://ya.ru/device"));
    app.on_login_copy(|| {
        with_ctx(|c| {
            sys::copy_text(&c.ui().global::<App>().get_login_code());
            c.toast("Код скопирован");
        })
    });
    app.on_menu_playlist(|i| with_ctx(|c| c.menu_playlist(i.max(0) as usize)));
    app.on_jump_queue(|i| with_ctx(|c| c.player.send(Cmd::Jump(i.max(0) as usize))));
    app.on_open_plus(|| sys::open_url("https://plus.yandex.ru/"));
    app.on_open_wave_fact(|| {
        with_ctx(|c| {
            let ui = c.ui();
            let app = ui.global::<App>();
            let message = app.get_wave_message();
            if app.get_page() != Page::Wave || app.get_wave_fact_open() || !message.fact || message.text.is_empty() {
                return;
            }
            app.set_wave_fact_backdrop(wave_fact_backdrop(ui.window()).unwrap_or_default());
            app.set_wave_fact_open(true);
        });
    });
    app.on_close_wave_fact(|| {
        with_ctx(|c| {
            let ui = c.ui();
            let app = ui.global::<App>();
            app.set_wave_fact_open(false);
            app.set_wave_fact_backdrop(Image::default());
        });
    });
    app.on_open_wave_message(|| {
        with_ctx(|c| {
            let message = c.ui().global::<App>().get_wave_message();
            if !message.action_target.is_empty() {
                c.open_landing_target(message.action_target.as_str(), message.action_title.as_str(), false);
            }
        });
    });
    app.on_open_current_album(|| {
        with_ctx(|c| {
            let Some(t) = c.player.state().track.clone() else { return };
            let Some(a) = t.album_id.clone() else { return };
            c.ui().global::<App>().set_fullscreen(false);
            if t.id.starts_with("vk:") {
                // У треков ВКонтакте альбом открывается его же плейлистом (`vkpl:owner:id`).
                if let Some((owner, id)) = a.split_once('_') {
                    c.navigate(Page::ScPlaylist, Some(format!("vkpl:{owner}:{id}")), true);
                }
            } else if !t.id.starts_with("sc:") && !t.id.starts_with("yt:") {
                c.navigate(Page::List, Some(format!("album:{a}")), true);
            }
        })
    });
    app.on_open_current_artist(|i| {
        with_ctx(|c| {
            let Some(track) = c.player.state().track.clone() else { return };
            let Some(a) = track.artist_list.get(i.max(0) as usize).cloned() else { return };
            if c.open_sc_artist_ref(&track.id, &a.id, &a.name) {
                return;
            }
            c.ui().global::<App>().set_fullscreen(false);
            c.navigate(Page::Artist, Some(format!("artist:{}", a.id)), true);
        })
    });
    app.on_seek_lyric(|i| {
        with_ctx(|c| {
            let t = c.st.borrow().lyrics.get(i.max(0) as usize).map(|l| l.from);
            if let Some(t) = t.filter(|t| *t >= 0.0) {
                c.player.send(Cmd::Seek(t + 0.01));
                c.st.borrow_mut().lyrics_wheel_timer = None;
                c.ui().global::<App>().set_lyrics_scrolled(false);
                c.update_lyric_current(t + 0.01);
            }
        })
    });
    app.on_lyrics_wheel(|| with_ctx(|c| c.lyrics_wheel()));
    app.on_lyrics_mouse(|| with_ctx(|c| c.lyrics_mouse()));

    app.on_search_edited(|text| {
        with_ctx(|c| {
            let text = text.to_string();
            if text.trim().is_empty() {
                c.search_now(String::new());
                return;
            }
            let t = Timer::default();
            t.start(TimerMode::SingleShot, Duration::from_millis(350), move || with_ctx(|c| c.search_now(text.clone())));
            c.st.borrow_mut().search_timer = Some(t);
        })
    });
    app.on_reload_search_suggest(|| with_ctx(|c| c.reload_search_suggestions()));
    app.on_open_suggest(|i| {
        with_ctx(|c| {
            let ui = c.ui();
            let app = ui.global::<App>();
            if let Some(s) = app.get_search_suggest().row_data(i.max(0) as usize) {
                app.set_search_text(s.clone());
                c.search_now(s.to_string());
            }
        })
    });
    app.on_open_card(|block, i| with_ctx(|c| c.open_card(&block, i.max(0) as usize)));
    app.on_play_chart(|i| {
        with_ctx(|c| {
            let tracks = c.st.borrow().chart.clone();
            c.play_tracks(tracks, i.max(0) as usize, ListKind::Playlist, "414787002:1076", "Чарт");
        })
    });
    app.on_like_chart(|i| {
        with_ctx(|c| {
            let Some(t) = c.st.borrow().chart.get(i.max(0) as usize).cloned() else { return };
            c.like(t);
        })
    });
    app.on_play_result(|i| {
        with_ctx(|c| {
            let i = i.max(0) as usize;
            let Some(track) = c.st.borrow().results.get(i).cloned() else { return };
            // Пульт Станции активен: трек уходит на колонку (или тост, если трек не из Яндекса).
            if c.station_play(&track.id) {
                return;
            }
            if c.player.state().track.as_ref().is_some_and(|current| current.id == track.id) {
                c.player.send(Cmd::PlayPause);
            } else if track.id.starts_with("sc:") || track.id.starts_with("vk:") {
                // У трека SoundCloud/VK нет волны в Яндексе: играем выдачу списком, по кругу.
                let tracks = c.st.borrow().results.clone();
                let (sid, stitle) = if track.id.starts_with("vk:") { ("vksearch", "VK Музыка") } else { ("scsearch", "SoundCloud") };
                c.player.send(Cmd::PlayList {
                    source: Source::List { kind: ListKind::Tracks, id: sid.into(), title: stitle.into() },
                    tracks: tracks.into(),
                    start: i,
                    selected: true,
                    after: After::Loop,
                });
                c.start();
            } else {
                c.player.send(Cmd::TrackWave(track));
                c.start();
            }
        })
    });
    app.on_like_result(|i| {
        with_ctx(|c| {
            let Some(t) = c.st.borrow().results.get(i.max(0) as usize).cloned() else { return };
            c.like(t);
        })
    });

    app.on_artist_play(|| {
        with_ctx(|c| {
            if let Some((id, _)) = c.current_artist() {
                c.request_list(format!("artist-tracks:{id}"), None);
            }
        })
    });
    app.on_artist_play_track(|i| {
        with_ctx(|c| {
            let Some((id, _)) = c.current_artist() else { return };
            let Some(track) = c.st.borrow().artist_tracks.get(i.max(0) as usize).cloned() else { return };
            if c.player.state().track.as_ref().is_some_and(|current| current.id == track.id) {
                if !c.station_toggle() {
                    c.player.send(Cmd::PlayPause);
                }
            } else {
                c.request_list(format!("artist-tracks:{id}"), Some(track.id));
            }
        })
    });
    app.on_artist_like_track(|i| {
        with_ctx(|c| {
            let Some(t) = c.st.borrow().artist_tracks.get(i.max(0) as usize).cloned() else { return };
            c.like(t);
        })
    });
    app.on_artist_like(|| {
        with_ctx(|c| {
            let Some((id, name)) = c.current_artist() else { return };
            let liked = !c.st.borrow().liked_artists.contains(&id);
            c.like_entity("artists", id.clone(), id, name, liked);
        })
    });
    app.on_artist_pin(|| {
        with_ctx(|c| {
            if let Some((id, _)) = c.current_artist() {
                c.toggle_pin(format!("artist:{id}"));
            }
        })
    });
    app.on_artist_familiar(|| {
        with_ctx(|c| {
            if let Some((id, _)) = c.current_artist() {
                c.navigate(Page::List, Some(format!("familiar:{id}")), true);
            }
        })
    });

    app.on_set_quality(|q| {
        with_ctx(|c| {
            c.st.borrow_mut().cfg.quality = q.clamp(0, 2) as u8;
            c.apply_eq();
        })
    });
    app.on_eq_toggle(|| {
        with_ctx(|c| {
            let on = !c.st.borrow().cfg.eq_on;
            c.st.borrow_mut().cfg.eq_on = on;
            c.apply_eq();
        })
    });
    app.on_eq_set_band(|i, v| {
        with_ctx(|c| {
            {
                let mut st = c.st.borrow_mut();
                if let Some(g) = st.cfg.eq_gains.get_mut(i.max(0) as usize) {
                    *g = (v * 2.0).round() / 2.0;
                }
                st.cfg.eq_preset = 0;
            }
            c.apply_eq();
        })
    });
    app.on_eq_shape(|i, freq, q| {
        with_ctx(|c| {
            let Ok(i) = usize::try_from(i) else { return };
            if i >= 10 { return; }
            {
                let mut st = c.st.borrow_mut();
                st.cfg.eq_frequencies[i] = freq.round().clamp(20.0, 20_000.0);
                st.cfg.eq_q[i] = (q.clamp(0.3, 8.0) * 100.0).round() / 100.0;
                st.cfg.eq_preset = 0;
            }
            c.apply_eq();
        })
    });
    app.on_eq_reset_band(|i| {
        with_ctx(|c| {
            let Ok(i) = usize::try_from(i) else { return };
            if i >= 10 { return; }
            {
                let mut st = c.st.borrow_mut();
                st.cfg.eq_frequencies[i] = crate::eq::FREQS[i];
                st.cfg.eq_q[i] = crate::eq::DEFAULT_Q;
                st.cfg.eq_gains[i] = 0.0;
                st.cfg.eq_preset = 0;
            }
            c.apply_eq();
        })
    });
    app.on_eq_set_preamp(|v| {
        with_ctx(|c| {
            c.st.borrow_mut().cfg.eq_preamp = (v * 20.0).round() / 20.0;
            c.apply_eq();
        })
    });
    app.on_eq_select_preset(|i| {
        with_ctx(|c| {
            let i = (i.max(0) as usize).min(crate::eq::PRESETS.len() - 1);
            {
                let mut st = c.st.borrow_mut();
                st.cfg.eq_preset = i;
                if i > 0 {
                    st.cfg.eq_gains = crate::eq::PRESETS[i].1;
                    st.cfg.eq_frequencies = crate::eq::FREQS;
                    st.cfg.eq_q = [crate::eq::DEFAULT_Q; 10];
                    st.cfg.eq_preamp = 1.0;
                }
            }
            c.apply_eq();
        })
    });
    app.on_reset_wave(|| {
        with_ctx(|c| {
            c.st.borrow_mut().trailer = None;
            c.player.send(Cmd::Wave(Source::Wave));
            c.start();
        })
    });
    app.on_open_wave_filters(|| with_ctx(|ctx| ctx.open_wave_filters()));
    app.on_select_wave_filter(|group, option| with_ctx(|ctx| ctx.select_wave_filter(group, option)));
    app.on_apply_wave_filters(|| with_ctx(|ctx| ctx.apply_wave_filters()));
    app.on_row_open_album(|block, i| {
        with_ctx(|c| {
            let Some(t) = c.row_track(&block, i.max(0) as usize) else { return };
            if let Some(vk) = t.id.strip_prefix("vk:") {
                // Альбом ВКонтакте открываем его же плейлистом: album_id = «{owner}_{id}».
                let _ = vk;
                if let Some((owner, id)) = t.album_id.as_deref().and_then(|a| a.split_once('_')) {
                    c.navigate(Page::ScPlaylist, Some(format!("vkpl:{owner}:{id}")), true);
                } else {
                    c.toast(format!("У трека «{}» нет альбома", t.title));
                }
                return;
            }
            if t.id.starts_with("sc:") || t.id.starts_with("yt:") {
                return;
            }
            if let Some(a) = t.album_id {
                c.st.borrow_mut().focus_track = Some(t.id.clone());
                c.navigate(Page::List, Some(format!("album:{a}")), true);
            }
        })
    });
    app.on_row_open_artist(|block, i, j| {
        with_ctx(|c| {
            let Some(t) = c.row_track(&block, i.max(0) as usize) else { return };
            if let Some(a) = t.artist_list.get(j.max(0) as usize) {
                if c.open_sc_artist_ref(&t.id, &a.id, &a.name) {
                    return;
                }
                c.navigate(Page::Artist, Some(format!("artist:{}", a.id)), true);
            }
        })
    });
    app.on_list_trailer(|| {
        with_ctx(|c| {
            let Some(data) = c.list() else { return };
            let Data::List(l) = &*data else { return };
            let path = match (&l.playlist, &l.album) {
                (Some(p), _) => format!("users/{}/playlists/{}", p.uid, p.kind),
                (_, Some(a)) => format!("albums/{}", a.id),
                _ => return,
            };
            c.play_trailer(path);
        })
    });
    app.on_artist_trailer(|| {
        with_ctx(|c| {
            if let Some((id, _)) = c.current_artist() {
                c.play_trailer(format!("artists/{id}"));
            }
        })
    });
    app.on_list_download(|| {
        with_ctx(|c| {
            let Some(data) = c.list() else { return };
            let Data::List(l) = &*data else { return };
            c.download_tracks(l.title.clone(), l.tracks.to_vec());
        })
    });
    app.set_eq_presets(ModelRc::from(Rc::new(VecModel::from(
        crate::eq::PRESETS.iter().map(|p| SharedString::from(p.0)).collect::<Vec<_>>(),
    ))));
    with_ctx(|c| c.apply_eq());
}
