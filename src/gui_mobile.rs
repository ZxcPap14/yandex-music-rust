//! Мобильное приложение (Android): окно Slint поверх Slint Android backend в стиле
//! официального Яндекс Музыки. Ядро (вход, сервисы, плеер, анти-цензура) — общие модули крейта
//! `music_rust`. Фоновые потоки общаются с UI через канал: таймер на UI-потоке разбирает события.

use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::api::{Account, AccountError, Api, Card, Track, WheelAction};
use crate::config::{Config, LoginStorage};
use crate::player::{After, Cmd, ListKind, Player, Repeat, Source, Status};

slint::include_modules!();

const DEVICE_URL: &str = "https://ya.ru/device";
const LIKES_TITLE: &str = "Мне нравится";
/// ОЗУ — только горячий LRU обложек; постоянное хранение сжатых байтов — дисковый кэш (images::disk).
const COVER_CACHE_MAX_BYTES: usize = 12 * 1024 * 1024;
const COVER_RETRY_AFTER: Duration = Duration::from_secs(30);

const SC_CHIPS: [&str; 8] = ["Lo-Fi", "Phonk", "House", "Techno", "Hip-Hop", "Рэп", "Джаз", "Рок"];
const YA_SEARCH_TABS: [&str; 4] = ["Треки", "Исполнители", "Альбомы", "Плейлисты"];
const SC_SEARCH_TABS: [&str; 3] = ["Треки", "Плейлисты", "Исполнители"];
const YT_SEARCH_TABS: [&str; 2] = ["Треки", "Плейлисты"];
const VK_SEARCH_TABS: [&str; 2] = ["Треки", "Плейлисты"];

fn search_tabs_for(service: i32) -> &'static [&'static str] {
    match service {
        1 => &SC_SEARCH_TABS,
        2 => &YT_SEARCH_TABS,
        3 => &VK_SEARCH_TABS,
        _ => &YA_SEARCH_TABS,
    }
}

#[derive(Clone)]
enum CardTarget {
    Likes,
    /// uid, kind
    YaPlaylist(String, String),
    YaAlbum(String),
    ScPlaylist(String),
    YtPlaylist(String),
    VkPlaylist(String),
    Artist { service: i32, id: String, name: String },
}

#[derive(Clone)]
struct CardEntry {
    title: String,
    subtitle: String,
    cover: Option<String>,
    round: bool,
    target: CardTarget,
}

struct WheelEntry {
    name: String,
    description: String,
    cover: Option<String>,
    round: bool,
    action: WheelAction,
}

#[derive(Clone)]
enum SubRequest {
    Likes(i32),
    YaPlaylist { uid: String, kind: String },
    YaAlbum(String),
    Sc(String),
    Yt(String),
    Vk(String),
    /// Все треки исполнителя по популярности (из «Популярные треки >»).
    ArtistTracks { id: String, name: String, cover: String, round: bool },
}

/// Размер окна строк в под-экране: рендерим только видимый кусок больших списков.
const SUB_WIN: usize = 30;
/// Сколько id треков подгружать за раз в «Мне нравится».
const SUB_CHUNK: usize = 40;

/// title, subtitle, cover url, round, can_wave, tracks
type SubLoaded = (String, String, String, bool, bool, crate::api::Res<Vec<Track>>);

struct SubList {
    title: String,
    cover_url: String,
    tracks: Vec<Track>,
    can_wave: bool,
}

enum HomeData {
    Rows(Vec<Track>),
    Cards(Vec<CardEntry>),
}

struct CollData {
    artists: Vec<CardEntry>,
    cards: Vec<CardEntry>,
    artists_title: String,
    cards_title: String,
    artists_open: bool,
    likes_cover: String,
    likes_title: String,
    likes_sub: String,
}

struct ArtistData {
    id: String,
    name: String,
    sub: String,
    cover_url: String,
    round: bool,
    tracks: Vec<Track>,
    cards: Vec<CardEntry>,
    cards_title: String,
    can_wave: bool,
}

#[derive(Clone)]
struct ArtistState {
    service: i32,
    id: String,
    name: String,
    tracks: Vec<Track>,
    cards: Vec<CardEntry>,
    can_wave: bool,
}

struct LyricsData {
    track_id: String,
    lines: Vec<String>,
    /// (from, to) для каждой строки; пусто, если текст без синхронизации.
    synced: Vec<(f32, f32)>,
    plain: bool,
    source: String,
}

enum SearchData {
    Tracks(Vec<Track>),
    Cards(Vec<CardEntry>),
}

/// LRU-кэш обложек: ключ — URL (он разный для разных размеров), бюджет по байтам.
struct CoverCache {
    map: HashMap<String, (Image, u32, usize)>,
    order: VecDeque<String>,
    bytes: usize,
}

impl CoverCache {
    fn new() -> Self {
        CoverCache { map: HashMap::new(), order: VecDeque::new(), bytes: 0 }
    }

    fn get(&mut self, url: &str, px: u32) -> Option<Image> {
        let (img, stored) = {
            let (img, stored_px, _) = self.map.get(url)?;
            (img.clone(), *stored_px)
        };
        if stored < px {
            return None;
        }
        if let Some(pos) = self.order.iter().position(|u| u == url) {
            self.order.remove(pos);
        }
        self.order.push_back(url.to_string());
        Some(img)
    }

    fn insert(&mut self, url: String, px: u32, img: Image) {
        let size = img.size();
        let nbytes = size.width as usize * size.height as usize * 4;
        if let Some((_, _, old)) = self.map.remove(&url) {
            self.bytes = self.bytes.saturating_sub(old);
        }
        if let Some(pos) = self.order.iter().position(|u| u == &url) {
            self.order.remove(pos);
        }
        self.map.insert(url.clone(), (img, px, nbytes));
        self.order.push_back(url);
        self.bytes += nbytes;
        while self.bytes > COVER_CACHE_MAX_BYTES && self.order.len() > 1 {
            let Some(old) = self.order.pop_front() else { break };
            if let Some((_, _, sz)) = self.map.remove(&old) {
                self.bytes = self.bytes.saturating_sub(sz);
            }
        }
    }
}

/// Последние значения, отправленные в UI: sync_player вызывает сеттеры только при изменении.
#[derive(Default)]
struct Cache {
    logged_in: Option<bool>,
    vk_logged_in: Option<bool>,
    sc_logged_in: Option<bool>,
    yt_logged_in: Option<bool>,
    account_name: String,
    account_sub: String,
    has_track: Option<bool>,
    wave_started: Option<bool>,
    wave_title: String,
    wave_mode: Option<bool>,
    wave_artist: String,
    source_title: String,
    track_title: String,
    track_version: String,
    track_artists: String,
    track_explicit: Option<bool>,
    track_liked: Option<bool>,
    has_track_wave: Option<bool>,
    playing: Option<bool>,
    loading: Option<bool>,
    pos_text: String,
    dur_text: String,
    progress: f32,
    repeat_mode: Option<i32>,
    shuffle: Option<bool>,
    sub_playing: Option<bool>,
    error_text: String,
    toast_text: String,
    lyrics_current: Option<i32>,
}

/// Слот фоновой задачи доминирующего цвета обложки (один рабочий поток).
type BgSlot = Arc<(Mutex<Option<String>>, Condvar)>;

struct State {
    cfg: Config,
    player: Player,
    uid: String,
    service: i32,
    tab: i32,
    sheet_open: bool,
    covers: RefCell<CoverCache>,
    pending_covers: RefCell<HashSet<String>>,
    failed_covers: RefCell<HashMap<String, Instant>>,
    cover_tx: Sender<(String, u32)>,
    // Колесо волны (Яндекс)
    wheel: Vec<WheelEntry>,
    wheel_model: Rc<VecModel<MWheel>>,
    wheel_urls: Vec<String>,
    wheel_center: i32,
    wheel_loading: bool,
    // Главная (SC / YT / VK)
    home_tracks: Vec<Track>,
    home_model: Rc<VecModel<MRow>>,
    home_urls: Vec<String>,
    home_cards: Vec<CardEntry>,
    home_cards_model: Rc<VecModel<MCard>>,
    home_cards_urls: Vec<String>,
    home_title: String,
    home_sub: String,
    home_loaded: bool,
    home_loading: bool,
    home_service: i32,
    home_gen: u64,
    // Коллекция
    coll_artists: Vec<CardEntry>,
    coll_artists_model: Rc<VecModel<MCard>>,
    coll_artists_urls: Vec<String>,
    coll_cards: Vec<CardEntry>,
    coll_cards_model: Rc<VecModel<MCard>>,
    coll_cards_urls: Vec<String>,
    coll_artists_open: bool,
    coll_cards_title: String,
    coll_likes_cover_url: String,
    coll_loaded: bool,
    coll_busy: bool,
    coll_service: i32,
    coll_gen: u64,
    // Страница списка
    sub: Option<SubList>,
    sub_rows_model: Rc<VecModel<MRow>>,
    sub_urls: Vec<String>,
    sub_gen: u64,
    sub_focus_track: Option<String>,
    // Окно строк под-экрана: sub_rows_model держит только tracks[sub_win_start..].
    sub_win_start: usize,
    sub_count: usize,
    // Возврат из «популярных треков» обратно на страницу исполнителя.
    return_artist: bool,
    // Вернуться в открытый плеер после закрытия страниц, открытых из плеера (исполнитель/альбом).
    return_player: bool,
    // Поиск
    search_tab: i32,
    search_last_query: String,
    search_tracks: Vec<Track>,
    search_rows_model: Rc<VecModel<MRow>>,
    search_rows_urls: Vec<String>,
    search_cards: Vec<CardEntry>,
    search_cards_model: Rc<VecModel<MCard>>,
    search_cards_urls: Vec<String>,
    search_gen: Arc<AtomicU64>,
    // Исполнитель
    artist: Option<ArtistState>,
    artist_model: Rc<VecModel<MRow>>,
    artist_urls: Vec<String>,
    artist_cards_model: Rc<VecModel<MCard>>,
    artist_cards_urls: Vec<String>,
    artist_cover_url: String,
    artist_gen: u64,
    artist_pick: Vec<(i32, String, String)>,
    // Контекстное меню трека (долгое нажатие на «…»): добавлять в плейлисты и т.д.
    ctx_track: Option<Track>,
    ctx_playlists: Vec<(String, String)>,
    // Текст песни
    lyrics_open: bool,
    lyrics_busy: bool,
    lyrics: Option<LyricsData>,
    lyrics_pending: String,
    lyrics_gen: u64,
    // Обновления
    update_state: i32,
    update_version: String,
    update_msg: String,
    update_release: Option<crate::update::Release>,
    update_busy: bool,
    update_gen: u64,
    cache: Cache,
    bg_slot: BgSlot,
    login_gen: u64,
    wave_gen: u64,
    chip_gen: u64,
    likes_rev: u64,
    vk_gen: u64,
    vk_url: String,
    sc_gen: u64,
    sc_open_url: String,
    service_error: Option<(String, Instant)>,
    toast: Option<(String, Instant)>,
    track_cover_url: String,
    track_bg_url: String,
    cur_track_id: String,
    diag_next: Option<Instant>,
    diag_cpu: Option<(u64, Instant)>,
    diag_mem_text: String,
    login_copied_at: Option<Instant>,
}

/// События фоновых потоков для UI-потока.
enum Event {
    LoginCode { gen: u64, code: String },
    LoginFailed { gen: u64, message: String },
    LoginNeedsCode { gen: u64 },
    LoginDone { gen: u64, cfg: Config, sealed: bool, account: Account },
    Revoked,
    Wheel { res: crate::api::Res<Vec<WheelEntry>> },
    Home { gen: u64, service: i32, res: crate::api::Res<HomeData> },
    Chip { gen: u64, title: String, res: crate::api::Res<Vec<Track>> },
    ScWave { gen: u64, res: crate::api::Res<Vec<Track>> },
    Coll { gen: u64, service: i32, res: crate::api::Res<CollData> },
    Sub { gen: u64, res: SubLoaded },
    SubAppend { gen: u64, tracks: Vec<Track> },
    SubDone { gen: u64 },
    CtxPlaylists { res: crate::api::Res<Vec<(String, String)>> },
    CtxAddDone { res: crate::api::Res<()> },
    Artist { gen: u64, res: crate::api::Res<ArtistData> },
    Search { gen: u64, tab: i32, round: bool, res: crate::api::Res<SearchData> },
    Lyrics { gen: u64, res: crate::api::Res<LyricsData> },
    UpdateChecked { gen: u64, res: Result<Option<crate::update::Release>, String> },
    UpdateProgress { gen: u64, done: u64, total: u64 },
    UpdateReady { gen: u64, res: Result<String, String> },
    Cover { url: String, px: u32, buf: slint::SharedPixelBuffer<slint::Rgba8Pixel> },
    CoverFailed { url: String },
    BgColor { url: String, color: slint::Color, home: slint::Color },
    LikeDone { err: Option<String> },
    VkOpen { gen: u64, url: String },
    VkCodeRequired { gen: u64 },
    VkCodeAccepted { gen: u64 },
    VkError { gen: u64, message: String },
    VkFailed { gen: u64, message: String },
    VkDone { gen: u64 },
    ScLogin { gen: u64, res: crate::api::Res<()> },
}

fn title_of(t: &Track) -> String {
    if t.version.is_empty() {
        t.title.clone()
    } else {
        format!("{} ({})", t.title, t.version)
    }
}

fn fmt_time(secs: f32) -> String {
    let s = secs.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

fn account_error_text(e: &AccountError) -> String {
    match e {
        AccountError::Forbidden => "Яндекс Музыка отклонила запрос аккаунта (403)".into(),
        AccountError::Unauthorized => "Яндекс Музыка не приняла токен — войдите ещё раз".into(),
        AccountError::Unavailable(m) => format!("Не удалось подключиться к Яндекс Музыке: {m}"),
    }
}

fn service_enabled(cfg: &Config, svc: i32) -> bool {
    match svc {
        0 => cfg.service_yandex,
        1 => cfg.service_soundcloud,
        2 => cfg.service_youtube,
        3 => cfg.service_vk,
        _ => false,
    }
}

fn service_title(svc: i32) -> &'static str {
    match svc {
        1 => "SoundCloud",
        2 => "YouTube Music",
        3 => "ВКонтакте",
        _ => "Яндекс Музыка",
    }
}

fn track_liked(st: &State, id: &str) -> bool {
    if id.starts_with("sc:") || id.starts_with("yt:") || id.starts_with("vk:") {
        crate::sc::is_liked(id)
    } else {
        st.player.is_liked(id)
    }
}

fn say(st: &mut State, msg: impl Into<String>) {
    st.toast = Some((msg.into(), Instant::now()));
}

fn is_yandex_id(id: &str) -> bool {
    !(id.starts_with("sc:") || id.starts_with("yt:") || id.starts_with("vk:"))
}

fn string_model<I: IntoIterator<Item = String>>(items: I) -> ModelRc<SharedString> {
    let v: Vec<SharedString> = items.into_iter().map(SharedString::from).collect();
    Rc::new(VecModel::from(v)).into()
}

/// Картинка обложки из кэша; если её ещё нет — запускает загрузку в фоне и вернёт пустую.
fn cover_for(st: &State, url: &str, px: u32) -> Image {
    let url = url.trim();
    // Отсекаем битые адреса вида "https://" (пустой хост) — иначе сеть пишет ошибку в лог.
    let host = url.split("://").nth(1).unwrap_or("").split('/').next().unwrap_or("");
    if url.is_empty() || (url.contains("://") && host.is_empty()) {
        return Image::default();
    }
    if let Some(img) = st.covers.borrow_mut().get(url, px) {
        return img;
    }
    let retry = match st.failed_covers.borrow().get(url) {
        Some(at) => at.elapsed() >= COVER_RETRY_AFTER,
        None => true,
    };
    if retry && st.pending_covers.borrow_mut().insert(url.to_string()) {
        st.failed_covers.borrow_mut().remove(url);
        let _ = st.cover_tx.send((url.to_string(), px));
    }
    Image::default()
}

fn decode_cover(bytes: &[u8], px: u32) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let mut img = image::load_from_memory(bytes).ok()?.to_rgba8();
    if img.width() > px || img.height() > px {
        let (w, h) = if img.width() >= img.height() {
            (px, (px as u64 * img.height() as u64 / img.width() as u64).max(1) as u32)
        } else {
            ((px as u64 * img.width() as u64 / img.height() as u64).max(1) as u32, px)
        };
        img = image::imageops::resize(&img, w, h, image::imageops::FilterType::CatmullRom);
    }
    Some(slint::SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height()))
}

fn build_rows(st: &State, tracks: &[Track], cur: &str) -> (Vec<MRow>, Vec<String>) {
    let mut urls = Vec::with_capacity(tracks.len());
    let rows = tracks
        .iter()
        .map(|t| {
            let url = t.cover_url(160).unwrap_or_default();
            let cover = cover_for(st, &url, 160);
            urls.push(url.trim().to_string());
            MRow {
                title: title_of(t).into(),
                subtitle: t.artists.clone().into(),
                cover,
                explicit: t.explicit,
                liked: track_liked(st, &t.id),
                current: !cur.is_empty() && t.id == cur,
            }
        })
        .collect();
    (rows, urls)
}

fn build_cards(st: &State, cards: &[CardEntry], px: u32) -> (Vec<MCard>, Vec<String>) {
    let mut urls = Vec::with_capacity(cards.len());
    let v = cards
        .iter()
        .map(|c| {
            let url = c.cover.clone().unwrap_or_default();
            let cover = cover_for(st, &url, px);
            urls.push(url.trim().to_string());
            MCard {
                title: c.title.clone().into(),
                subtitle: c.subtitle.clone().into(),
                cover,
                round: c.round,
            }
        })
        .collect();
    (v, urls)
}

fn cur_id(st: &State) -> String {
    st.player.state().track.map(|t| t.id).unwrap_or_default()
}

fn refresh_wheel(st: &mut State) {
    let mut urls = Vec::with_capacity(st.wheel.len());
    let v: Vec<MWheel> = st
        .wheel
        .iter()
        .map(|w| {
            let url = w.cover.clone().unwrap_or_default();
            let cover = cover_for(st, &url, 240);
            urls.push(url.trim().to_string());
            MWheel {
                name: w.name.clone().into(),
                description: w.description.clone().into(),
                cover,
                round: w.round,
            }
        })
        .collect();
    st.wheel_urls = urls;
    st.wheel_model.set_vec(v);
}

/// Обновляет в строках списка только флаги «лайкнут» и «играет сейчас».
fn sync_row_flags(st: &State, model: &Rc<VecModel<MRow>>, tracks: &[Track], cur: &str) {
    for (i, t) in tracks.iter().enumerate() {
        let cur_flag = !cur.is_empty() && t.id == cur;
        let liked = track_liked(st, &t.id);
        if let Some(mut row) = model.row_data(i) {
            if row.current != cur_flag || row.liked != liked {
                row.current = cur_flag;
                row.liked = liked;
                model.set_row_data(i, row);
            }
        }
    }
}

fn sync_all_row_flags(st: &State) {
    let cur = cur_id(st);
    sync_row_flags(st, &st.home_model, &st.home_tracks, &cur);
    if let Some(sub) = &st.sub {
        let end = (st.sub_win_start + st.sub_rows_model.row_count()).min(sub.tracks.len());
        if st.sub_win_start < end {
            sync_row_flags(st, &st.sub_rows_model, &sub.tracks[st.sub_win_start..end], &cur);
        }
    }
    if let Some(a) = &st.artist {
        sync_row_flags(st, &st.artist_model, &a.tracks, &cur);
    }
    sync_row_flags(st, &st.search_rows_model, &st.search_tracks, &cur);
}

/// Пришедшая обложка: точечно подставляет её в уже показанные строки/карточки/колесо.
fn patch_rows(model: &Rc<VecModel<MRow>>, urls: &[String], url: &str, img: &Image) {
    for (i, u) in urls.iter().enumerate() {
        if u == url {
            if let Some(mut row) = model.row_data(i) {
                row.cover = img.clone();
                model.set_row_data(i, row);
            }
        }
    }
}

fn patch_cards(model: &Rc<VecModel<MCard>>, urls: &[String], url: &str, img: &Image) {
    for (i, u) in urls.iter().enumerate() {
        if u == url {
            if let Some(mut row) = model.row_data(i) {
                row.cover = img.clone();
                model.set_row_data(i, row);
            }
        }
    }
}

fn patch_wheel(model: &Rc<VecModel<MWheel>>, urls: &[String], url: &str, img: &Image) {
    for (i, u) in urls.iter().enumerate() {
        if u == url {
            if let Some(mut row) = model.row_data(i) {
                row.cover = img.clone();
                model.set_row_data(i, row);
            }
        }
    }
}

fn patch_cover(st: &mut State, url: &str, img: &Image) {
    patch_rows(&st.home_model, &st.home_urls, url, img);
    patch_rows(&st.sub_rows_model, &st.sub_urls, url, img);
    patch_rows(&st.search_rows_model, &st.search_rows_urls, url, img);
    patch_rows(&st.artist_model, &st.artist_urls, url, img);
    patch_cards(&st.home_cards_model, &st.home_cards_urls, url, img);
    patch_cards(&st.coll_artists_model, &st.coll_artists_urls, url, img);
    patch_cards(&st.coll_cards_model, &st.coll_cards_urls, url, img);
    patch_cards(&st.search_cards_model, &st.search_cards_urls, url, img);
    patch_cards(&st.artist_cards_model, &st.artist_cards_urls, url, img);
    patch_wheel(&st.wheel_model, &st.wheel_urls, url, img);
}

/// Волна в любом её виде (обычная, по карточке/артисту, по треку).
fn is_wave_source(src: &Source) -> bool {
    !matches!(src, Source::List { .. })
}

/// Волна, запущенная не с главного экрана (плашка режима с крестиком), как в десктопе.
fn is_wave_mode(src: &Source) -> bool {
    match src {
        Source::Wheel { .. } => !src.personal_wave(),
        Source::SharedWave { .. } | Source::Seed { .. } => true,
        _ => false,
    }
}

fn wave_title(src: &Source) -> String {
    match src {
        // На главной всегда «Моя волна», а для персональной волны по треку — её заголовок.
        Source::Seed { header, .. } if !header.trim().is_empty() => header.clone(),
        _ => "Моя волна".into(),
    }
}

fn source_title(src: &Source) -> String {
    match src {
        Source::List { title, .. } => title.clone(),
        Source::Wave => "Моя волна".into(),
        Source::Wheel { title, .. } | Source::SharedWave { title, .. } => {
            if title.is_empty() { "Моя волна".into() } else { title.clone() }
        }
        Source::Seed { header, title, .. } => {
            if header.is_empty() {
                if title.is_empty() { "Моя волна".into() } else { title.clone() }
            } else {
                header.clone()
            }
        }
    }
}

fn request_bg(st: &State, url: &str) {
    let (lock, cv) = &*st.bg_slot;
    let mut slot = lock.lock().unwrap();
    *slot = Some(url.to_string());
    cv.notify_one();
}

fn set_bool(slot: &mut Option<bool>, value: bool, set: impl FnOnce(bool)) {
    if *slot != Some(value) {
        *slot = Some(value);
        set(value);
    }
}

fn set_int(slot: &mut Option<i32>, value: i32, set: impl FnOnce(i32)) {
    if *slot != Some(value) {
        *slot = Some(value);
        set(value);
    }
}

fn set_str(slot: &mut String, value: String, set: impl FnOnce(SharedString)) {
    if slot != &value {
        slot.clone_from(&value);
        set(value.into());
    }
}

fn sub_contains_current(st: &State) -> bool {
    let s = st.player.state();
    match (&st.sub, &s.track) {
        (Some(sub), Some(t)) => s.playing && sub.tracks.iter().any(|x| x.id == t.id),
        _ => false,
    }
}

fn push_settings(ui: &AppWindow, cfg: &Config) {
    ui.set_anticensor(cfg.anticensor);
    ui.set_allow_explicit(cfg.allow_explicit);
    ui.set_crossfade_on(cfg.crossfade);
    ui.set_crossfade_seconds(cfg.crossfade_seconds as i32);
    ui.set_svc_yandex(cfg.service_yandex);
    ui.set_svc_soundcloud(cfg.service_soundcloud);
    ui.set_svc_youtube(cfg.service_youtube);
    ui.set_svc_vk(cfg.service_vk);
}

fn play_list(player: &Player, tracks: &[Track], start: usize, kind: ListKind, id: &str, title: &str) {
    if tracks.is_empty() {
        return;
    }
    let start = start.min(tracks.len() - 1);
    player.send(Cmd::PlayList {
        source: Source::List { kind, id: id.to_string(), title: title.to_string() },
        tracks: tracks.to_vec().into(),
        start,
        selected: true,
        after: After::Loop,
    });
}

fn play_row(player: &Player, tracks: &[Track], index: usize, kind: ListKind, id: &str, title: &str) {
    let Some(t) = tracks.get(index) else { return };
    if player.state().track.map(|c| c.id == t.id).unwrap_or(false) {
        player.send(Cmd::PlayPause);
        return;
    }
    play_list(player, tracks, index, kind, id, title);
}

fn play_all(player: &Player, tracks: &[Track], kind: ListKind, id: &str, title: &str) {
    if let Some(cur) = player.state().track {
        if tracks.iter().any(|t| t.id == cur.id) {
            player.send(Cmd::PlayPause);
            return;
        }
    }
    play_list(player, tracks, 0, kind, id, title);
}

fn close_sub_ui(ui: &AppWindow, st: &mut State) {
    st.sub_gen += 1;
    st.sub = None;
    st.sub_win_start = 0;
    st.sub_count = 0;
    ui.set_sub_start(0);
    ui.set_sub_count(0);
    st.sub_rows_model.set_vec(Vec::<MRow>::new());
    st.sub_urls.clear();
    ui.set_sub_open(false);
    ui.set_sub_busy(false);
    ui.set_sub_playing(false);
    ui.set_sub_can_wave(false);
    ui.set_sub_round(true);
    ui.set_sub_cover(Image::default());
}

fn clear_artist_ui(ui: &AppWindow, st: &mut State) {
    st.artist_gen += 1;
    st.artist = None;
    st.artist_cover_url.clear();
    st.artist_model.set_vec(Vec::<MRow>::new());
    st.artist_urls.clear();
    st.artist_cards_model.set_vec(Vec::<MCard>::new());
    st.artist_cards_urls.clear();
    ui.set_artist_open(false);
    ui.set_artist_busy(false);
    ui.set_artist_cover(Image::default());
    ui.set_artist_can_wave(false);
    ui.set_artist_can_play(false);
}

fn close_artist_ui(ui: &AppWindow, st: &mut State) {
    // Плеер под страницей исполнителя не закрывается: просто убираем страницу.
    clear_artist_ui(ui, st);
}

fn close_lyrics_ui(ui: &AppWindow, st: &mut State) {
    st.lyrics_open = false;
    st.lyrics_busy = false;
    st.lyrics_gen += 1;
    st.lyrics_pending.clear();
    st.lyrics = None;
    ui.set_lyrics_open(false);
    ui.set_lyrics_busy(false);
    ui.set_lyrics_lines(string_model(Vec::<String>::new()));
    ui.set_lyrics_source(SharedString::new());
    ui.set_lyrics_error(SharedString::new());
    st.cache.lyrics_current = None;
    ui.set_lyrics_current(-1);
}

fn reset_home(ui: &AppWindow, st: &mut State) {
    st.home_gen += 1;
    st.home_loaded = false;
    st.home_loading = false;
    st.home_service = -1;
    st.home_tracks.clear();
    st.home_model.set_vec(Vec::<MRow>::new());
    st.home_urls.clear();
    st.home_cards.clear();
    st.home_cards_model.set_vec(Vec::<MCard>::new());
    st.home_cards_urls.clear();
    st.home_title.clear();
    st.home_sub.clear();
    ui.set_home_title(SharedString::new());
    ui.set_home_sub(SharedString::new());
    ui.set_home_chips(string_model(Vec::<String>::new()));
    ui.set_page_error(SharedString::new());
}

fn reset_coll(ui: &AppWindow, st: &mut State) {
    st.coll_gen += 1;
    st.coll_loaded = false;
    st.coll_busy = false;
    st.coll_service = -1;
    st.coll_artists.clear();
    st.coll_artists_model.set_vec(Vec::<MCard>::new());
    st.coll_artists_urls.clear();
    st.coll_cards.clear();
    st.coll_cards_model.set_vec(Vec::<MCard>::new());
    st.coll_cards_urls.clear();
    st.coll_artists_open = false;
    st.coll_cards_title.clear();
    st.coll_likes_cover_url.clear();
    ui.set_coll_artists_open(false);
    ui.set_coll_cards_title(SharedString::new());
    ui.set_coll_likes_title("Мне нравится".into());
    ui.set_coll_likes_sub(SharedString::new());
    ui.set_coll_likes_cover(Image::default());
    ui.set_cards_busy(false);
}

fn clear_search(ui: &AppWindow, st: &mut State) {
    st.search_gen.fetch_add(1, Ordering::Relaxed);
    st.search_tracks.clear();
    st.search_cards.clear();
    st.search_rows_model.set_vec(Vec::<MRow>::new());
    st.search_cards_model.set_vec(Vec::<MCard>::new());
    st.search_rows_urls.clear();
    st.search_cards_urls.clear();
    ui.set_search_busy(false);
    ui.set_search_status(SharedString::new());
}

fn login_start(ui: &AppWindow, st: &mut State, tx: &Sender<Event>) {
    st.login_gen += 1;
    let gen = st.login_gen;
    let mut cfg = st.cfg.clone();
    let tx = tx.clone();
    ui.set_login_busy(true);
    ui.set_login_code(SharedString::new());
    ui.set_login_error(SharedString::new());
    ui.set_login_copied(false);
    st.login_copied_at = None;
    std::thread::spawn(move || {
        let dc = match crate::auth::device_code() {
            Ok(dc) => dc,
            Err(e) => {
                let _ = tx.send(Event::LoginFailed { gen, message: format!("Не удалось получить код: {e}") });
                return;
            }
        };
        let _ = tx.send(Event::LoginCode { gen, code: dc.user_code.clone() });
        let deadline = Instant::now() + Duration::from_secs(dc.expires_in);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_secs(dc.interval.max(1)));
            match crate::auth::poll(&dc.device_code) {
                crate::auth::Poll::Pending => continue,
                crate::auth::Poll::Failed(e) => {
                    let _ = tx.send(Event::LoginFailed { gen, message: format!("Вход не удался: {e}") });
                    return;
                }
                crate::auth::Poll::Done(t) => {
                    let account = Api::new(&t.access).account();
                    cfg.token = Some(t.access);
                    cfg.refresh_token = t.refresh;
                    cfg.token_expires = t.expires_in.map(|s| crate::config::now_secs().saturating_add(s));
                    match account {
                        Ok(account) => {
                            let sealed = cfg.seal_credentials();
                            let _ = tx.send(Event::LoginDone { gen, cfg, sealed, account });
                        }
                        Err(AccountError::Unauthorized) => {
                            let _ = tx.send(Event::LoginNeedsCode { gen });
                        }
                        Err(e) => {
                            let _ = tx.send(Event::LoginFailed { gen, message: account_error_text(&e) });
                        }
                    }
                    return;
                }
            }
        }
        let _ = tx.send(Event::LoginFailed {
            gen,
            message: "Код устарел — нажмите «Открыть ya.ru/device» ещё раз".into(),
        });
    });
}

fn restore_login(ui: &AppWindow, st: &mut State, tx: &Sender<Event>) {
    if !st.cfg.has_saved_login() {
        return;
    }
    let gen = st.login_gen;
    let mut cfg = st.cfg.clone();
    let tx = tx.clone();
    ui.set_login_busy(true);
    let _ = crate::config::log("Android: восстановление входа".to_string());
    std::thread::spawn(move || {
        let storage = cfg.resolve_login();
        let (renewed, account) = crate::auth::restore_account(&mut cfg);
        let sealed = match (renewed, storage) {
            _ if matches!(account, Err(AccountError::Forbidden | AccountError::Unauthorized)) => false,
            (true, _) => cfg.seal_credentials(),
            (_, LoginStorage::NeedsSealing) => cfg.seal_credentials(),
            _ => false,
        };
        let ev = match account {
            Ok(account) => Event::LoginDone { gen, cfg, sealed, account },
            Err(AccountError::Unauthorized) => Event::LoginNeedsCode { gen },
            Err(e) => Event::LoginFailed { gen, message: account_error_text(&e) },
        };
        let _ = tx.send(ev);
    });
}

fn start_wheel(st: &mut State, tx: &Sender<Event>) {
    if st.wheel_loading {
        return;
    }
    let Some(token) = st.cfg.token.clone() else {
        return;
    };
    st.wheel_loading = true;
    let tx = tx.clone();
    std::thread::spawn(move || {
        let res = Api::new(&token).wheel().map(|items| {
            items
                .into_iter()
                .map(|w| WheelEntry {
                    name: w.name,
                    description: w.description,
                    cover: w.cover.map(|c| crate::api::pic(&c, 240)),
                    round: w.round,
                    action: w.action,
                })
                .collect::<Vec<WheelEntry>>()
        });
        let _ = tx.send(Event::Wheel { res });
    });
}

fn finish_login(ui: &AppWindow, st: &mut State, tx: &Sender<Event>, cfg: Config, sealed: bool, account: Account) {
    let Some(token) = cfg.token.clone() else {
        ui.set_login_busy(false);
        ui.set_login_error("Вход не удался: сервер не выдал токен".into());
        return;
    };
    st.cfg.apply_login(cfg, Some(sealed));
    st.cfg.yandex_login_skipped = false;
    let _ = st.cfg.save();
    st.uid = account.uid.clone();
    ui.set_login_busy(false);
    ui.set_login_code(SharedString::new());
    ui.set_login_error(SharedString::new());
    ui.set_login_copied(false);
    st.login_copied_at = None;
    let _ = crate::config::log(format!("Android: вход выполнен, uid {}", st.uid));
    st.player.send(Cmd::Login { token, account });
    reset_home(ui, st);
    reset_coll(ui, st);
    if st.service == 0 {
        load_tab(ui, st, tx);
    }
}

fn yt_card(c: crate::yt::YtCard) -> CardEntry {
    let cover = if c.cover.trim().is_empty() { None } else { Some(c.cover.clone()) };
    CardEntry { title: c.title, subtitle: c.subtitle, cover, round: false, target: CardTarget::YtPlaylist(c.id) }
}

fn sc_playlist_card(p: crate::sc::ScPlaylist, service: i32) -> CardEntry {
    let cover = if p.cover.trim().is_empty() { None } else { Some(p.cover.clone()) };
    let target = if service == 3 { CardTarget::VkPlaylist(p.id.clone()) } else { CardTarget::ScPlaylist(p.id.clone()) };
    CardEntry { title: p.title, subtitle: p.author, cover, round: false, target }
}

fn ya_target(raw: &str, title: &str) -> Option<CardTarget> {
    if let Some(id) = raw.strip_prefix("album:") {
        return Some(CardTarget::YaAlbum(id.to_string()));
    }
    if let Some(rest) = raw.strip_prefix("playlist:") {
        let mut it = rest.splitn(2, ':');
        if let (Some(uid), Some(kind)) = (it.next(), it.next()) {
            return Some(CardTarget::YaPlaylist(uid.to_string(), kind.to_string()));
        }
    }
    if let Some(id) = raw.strip_prefix("artist:") {
        return Some(CardTarget::Artist { service: 0, id: id.to_string(), name: title.to_string() });
    }
    None
}

fn ya_card(c: &Card) -> Option<CardEntry> {
    let target = ya_target(&c.target, &c.title)?;
    Some(CardEntry {
        title: c.title.clone(),
        subtitle: c.subtitle.clone(),
        cover: c.covers.first().map(|u| crate::api::pic(u, 320)),
        round: c.round,
        target,
    })
}

fn load_tab(ui: &AppWindow, st: &mut State, tx: &Sender<Event>) {
    match st.tab {
        0 => load_home(ui, st, tx),
        2 => load_coll(ui, st, tx),
        _ => {}
    }
}

fn load_home(ui: &AppWindow, st: &mut State, tx: &Sender<Event>) {
    let svc = st.service;
    if svc == 0 {
        ui.set_home_title(SharedString::new());
        ui.set_home_sub(SharedString::new());
        ui.set_home_chips(string_model(Vec::<String>::new()));
        ui.set_status_text(SharedString::new());
        if st.wheel.is_empty() {
            start_wheel(st, tx);
        }
        return;
    }
    if st.home_loaded && st.home_service == svc {
        return;
    }
    if st.home_loading && st.home_service == svc {
        return;
    }
    st.home_gen += 1;
    let gen = st.home_gen;
    st.home_service = svc;
    st.home_loading = true;
    st.home_loaded = false;
    st.home_cards.clear();
    st.home_cards_model.set_vec(Vec::<MCard>::new());
    st.home_cards_urls.clear();
    match svc {
        1 => {
            ui.set_home_chips(string_model(SC_CHIPS.iter().map(|s| s.to_string())));
            st.home_title = LIKES_TITLE.to_string();
            st.home_sub.clear();
            ui.set_home_title(LIKES_TITLE.into());
            ui.set_home_sub(SharedString::new());
            st.home_cards.clear();
            st.home_cards_model.set_vec(Vec::<MCard>::new());
            st.home_cards_urls.clear();
            let tx = tx.clone();
            std::thread::spawn(move || {
                let rows = match crate::sc::liked_tracks() {
                    Ok(v) if !v.is_empty() => v,
                    _ => crate::sc::local_likes().into_iter().filter(|t| t.id.starts_with("sc:")).collect(),
                };
                let _ = tx.send(Event::Home { gen, service: 1, res: Ok(HomeData::Rows(rows)) });
            });
        }
        2 => {
            ui.set_home_chips(string_model(Vec::<String>::new()));
            st.home_title.clear();
            st.home_sub.clear();
            ui.set_home_title(SharedString::new());
            ui.set_home_sub(SharedString::new());
            st.home_cards.clear();
            st.home_cards_model.set_vec(Vec::<MCard>::new());
            st.home_cards_urls.clear();
            if !crate::yt::logged_in() {
                st.home_loading = false;
                st.home_loaded = true;
                st.home_sub = "Войдите в YouTube Music, чтобы увидеть подборки".into();
                ui.set_home_sub(st.home_sub.clone().into());
                return;
            }
            let tx = tx.clone();
            std::thread::spawn(move || {
                let res = crate::yt::home_sections().map(|secs| {
                    let mut seen: HashSet<String> = HashSet::new();
                    let mut cards: Vec<CardEntry> = Vec::new();
                    for s in secs {
                        for c in s.cards {
                            if !seen.insert(c.id.clone()) {
                                continue;
                            }
                            cards.push(yt_card(c));
                        }
                    }
                    cards.truncate(60);
                    HomeData::Cards(cards)
                });
                let _ = tx.send(Event::Home { gen, service: 2, res });
            });
        }
        3 => {
            ui.set_home_chips(string_model(Vec::<String>::new()));
            st.home_cards.clear();
            st.home_cards_model.set_vec(Vec::<MCard>::new());
            st.home_cards_urls.clear();
            st.home_title = "Моя музыка".to_string();
            ui.set_home_title("Моя музыка".into());
            if !crate::vk::is_logged_in() {
                st.home_loading = false;
                st.home_loaded = true;
                st.home_tracks.clear();
                st.home_model.set_vec(Vec::<MRow>::new());
                st.home_urls.clear();
                st.home_sub = "Войдите во ВКонтакте, чтобы слушать музыку".into();
                ui.set_home_sub(st.home_sub.clone().into());
                return;
            }
            let tx = tx.clone();
            std::thread::spawn(move || {
                let res = crate::vk::my_music().map(HomeData::Rows);
                let _ = tx.send(Event::Home { gen, service: 3, res });
            });
        }
        _ => {
            st.home_loading = false;
        }
    }
}

fn load_coll(ui: &AppWindow, st: &mut State, tx: &Sender<Event>) {
    let svc = st.service;
    if st.coll_loaded && st.coll_service == svc {
        return;
    }
    if st.coll_busy && st.coll_service == svc {
        return;
    }
    st.coll_busy = true;
    st.coll_service = svc;
    st.coll_gen += 1;
    let gen = st.coll_gen;
    ui.set_cards_busy(true);
    ui.set_page_error(SharedString::new());
    let tx = tx.clone();
    let token = st.cfg.token.clone();
    let uid = st.uid.clone();
    std::thread::spawn(move || {
        let res = fetch_coll(svc, token.as_deref(), &uid);
        let _ = tx.send(Event::Coll { gen, service: svc, res });
    });
}

fn fetch_coll(service: i32, token: Option<&str>, uid: &str) -> crate::api::Res<CollData> {
    let mut data = CollData {
        artists: Vec::new(),
        cards: Vec::new(),
        artists_title: "Любимые исполнители".into(),
        cards_title: "Плейлисты".into(),
        artists_open: false,
        likes_cover: String::new(),
        likes_title: LIKES_TITLE.into(),
        likes_sub: "Плейлист".into(),
    };
    match service {
        0 => {
            let token = token.ok_or_else(|| "Нет входа в Яндекс Музыку".to_string())?;
            if uid.is_empty() {
                return Err("Нет входа в Яндекс Музыку".into());
            }
            let api = Api::new(token);
            data.likes_cover = api.likes_cover(uid).map(|c| crate::api::pic(&c, 520)).unwrap_or_default();
            data.likes_sub = "Любимые треки".into();
            if let Ok(list) = api.liked_artists(uid) {
                data.artists = list
                    .into_iter()
                    .map(|a| {
                        let name = a.name.clone();
                        CardEntry {
                            title: a.name,
                            subtitle: "Исполнитель".into(),
                            cover: a.cover.map(|c| crate::api::pic(&c, 320)),
                            round: true,
                            target: CardTarget::Artist { service: 0, id: a.id, name },
                        }
                    })
                    .collect();
            }
            data.artists_open = !data.artists.is_empty();
            let list = api.playlists(uid)?;
            data.cards = list
                .into_iter()
                .map(|p| CardEntry {
                    title: p.title,
                    subtitle: p.owner,
                    cover: p.covers.first().map(|c| crate::api::pic(c, 320)),
                    round: false,
                    target: CardTarget::YaPlaylist(uid.to_string(), p.kind),
                })
                .collect();
            data.cards_title = "Мои плейлисты".into();
        }
        1 => {
            data.likes_sub = "Любимые треки".into();
            if let Ok(me) = crate::sc::me() {
                let pls = crate::sc::user_playlists(&me.id)?;
                data.cards = pls.into_iter().map(|p| sc_playlist_card(p, 1)).collect();
            }
        }
        2 => {
            data.likes_sub = "Любимые треки".into();
            if crate::yt::logged_in() {
                let list = match crate::yt::library_lists() {
                    Ok(v) if !v.is_empty() => Ok(v),
                    _ => crate::yt::home_lists(),
                };
                data.cards = list?.into_iter().map(yt_card).collect();
            }
        }
        3 => {
            data.likes_sub = "Любимые треки".into();
            if crate::vk::is_logged_in() {
                let list = crate::vk::playlists()?;
                data.cards = list.into_iter().map(|p| sc_playlist_card(p, 3)).collect();
            } else {
                data.likes_sub = "Войдите во ВКонтакте".into();
            }
        }
        _ => return Err("Неизвестный сервис".into()),
    }
    Ok(data)
}

fn fetch_sub(req: &SubRequest, token: Option<&str>, uid: &str) -> SubLoaded {
    match req {
        SubRequest::Likes(service) => {
            let service = *service;
            let label = format!("Мне нравится · {}", service_title(service));
            let mut cover = String::new();
            let res: crate::api::Res<Vec<Track>> = match service {
                0 => match token {
                    Some(t) if !uid.is_empty() => {
                        let api = Api::new(t);
                        cover = api.likes_cover(uid).map(|c| crate::api::pic(&c, 720)).unwrap_or_default();
                        api.liked_tracks(uid)
                    }
                    _ => Err("Нет входа в Яндекс Музыку".into()),
                },
                1 => match crate::sc::liked_tracks() {
                    Ok(v) if !v.is_empty() => Ok(v),
                    _ => Ok(crate::sc::local_likes().into_iter().filter(|t| t.id.starts_with("sc:")).collect()),
                },
                2 => match crate::yt::liked_tracks() {
                    Ok(v) => Ok(v),
                    Err(_) => Ok(crate::sc::local_likes().into_iter().filter(|t| t.id.starts_with("yt:")).collect()),
                },
                3 => crate::vk::liked_tracks(),
                _ => Err("Неизвестный сервис".into()),
            };
            (LIKES_TITLE.to_string(), label, cover, true, service == 0, res)
        }
        SubRequest::YaPlaylist { uid: u, kind } => match token {
            Some(t) if !u.is_empty() => match Api::new(t).playlist(u, kind) {
                Ok((p, tracks)) => (
                    p.title,
                    p.owner,
                    p.covers.first().map(|c| crate::api::pic(c, 720)).unwrap_or_default(),
                    false,
                    true,
                    Ok(tracks),
                ),
                Err(e) => ("Плейлист".into(), String::new(), String::new(), false, true, Err(e)),
            },
            _ => (
                "Плейлист".into(),
                String::new(),
                String::new(),
                false,
                false,
                Err("Нет входа в Яндекс Музыку".into()),
            ),
        },
        SubRequest::YaAlbum(id) => match token {
            Some(t) => match Api::new(t).album(id) {
                Ok((a, tracks)) => (
                    a.title,
                    a.artists,
                    a.cover.map(|c| crate::api::pic(&c, 720)).unwrap_or_default(),
                    false,
                    true,
                    Ok(tracks),
                ),
                Err(e) => ("Альбом".into(), String::new(), String::new(), false, true, Err(e)),
            },
            None => (
                "Альбом".into(),
                String::new(),
                String::new(),
                false,
                false,
                Err("Нет входа в Яндекс Музыку".into()),
            ),
        },
        SubRequest::Sc(id) => match crate::sc::playlist(id) {
            Ok(p) => {
                let cover = if p.cover.trim().is_empty() { String::new() } else { p.cover };
                (p.title, p.author, cover, false, false, Ok(p.tracks))
            }
            Err(e) => ("Плейлист".into(), String::new(), String::new(), false, false, Err(e)),
        },
        SubRequest::Yt(id) => match crate::yt::browse_playlist(id) {
            Ok(l) => {
                let cover = l.cover.trim().to_string();
                (l.title, l.subtitle, cover, false, false, Ok(l.tracks))
            }
            Err(e) => ("Плейлист".into(), String::new(), String::new(), false, false, Err(e)),
        },
        SubRequest::Vk(id) => {
            let out: crate::api::Res<(String, String, String, Vec<Track>)> = if id == "vk:my" {
                crate::vk::my_music().map(|tracks| ("Моя музыка".to_string(), String::new(), String::new(), tracks))
            } else {
                crate::vk::playlist(id).map(|p| {
                    let cover = if p.cover.trim().is_empty() { String::new() } else { p.cover };
                    (p.title, p.author, cover, p.tracks)
                })
            };
            match out {
                Ok((title, author, cover, tracks)) => (title, author, cover, false, false, Ok(tracks)),
                Err(e) => ("Плейлист".into(), String::new(), String::new(), false, false, Err(e)),
            }
        }
        SubRequest::ArtistTracks { id, name, cover, round } => {
            let res = match token {
                Some(t) => Api::new(t).artist_tracks(id),
                None => Err("Нет входа в Яндекс Музыку".into()),
            };
            ("Популярные треки".to_string(), name.clone(), cover.clone(), *round, false, res)
        }
    }
}

fn start_sub(ui: &AppWindow, st: &mut State, tx: &Sender<Event>, req: SubRequest) {
    // Плейлист/альбом открывается под плеером: если плеер был открыт, запоминаем возврат к нему.
    if ui.get_player_open() {
        st.return_player = true;
        ui.set_player_open(false);
    }
    // Плейлист/альбом, открытый поверх карточки исполнителя, закрывает её (без возврата в плеер).
    if ui.get_artist_open() {
        clear_artist_ui(ui, st);
    }
    ui.set_more_open(false);
    ui.set_artists_pick_open(false);
    st.sub_gen += 1;
    let gen = st.sub_gen;
    st.sub = None;
    st.sub_win_start = 0;
    st.sub_count = 0;
    ui.set_sub_start(0);
    ui.set_sub_count(0);
    st.sub_rows_model.set_vec(Vec::<MRow>::new());
    st.sub_urls.clear();
    ui.set_sub_open(true);
    ui.set_sub_scroll(0.0);
    ui.set_sub_title(SharedString::new());
    ui.set_sub_subtitle(SharedString::new());
    ui.set_sub_cover(Image::default());
    ui.set_sub_round(true);
    ui.set_sub_can_wave(false);
    ui.set_sub_busy(true);
    ui.set_sub_playing(false);
    let tx = tx.clone();
    let token = st.cfg.token.clone();
    let uid = st.uid.clone();
    if matches!(req, SubRequest::Likes(0)) {
        // Яндекс «Мне нравится»: сначала id, потом треки сегментами — не ждём весь список.
        let token = token.unwrap_or_default();
        std::thread::spawn(move || {
            let label = format!("Мне нравится · {}", service_title(0));
            if token.is_empty() || uid.is_empty() {
                let _ = tx.send(Event::Sub {
                    gen,
                    res: (LIKES_TITLE.to_string(), label, String::new(), true, true, Err("Нет входа в Яндекс Музыку".into())),
                });
                return;
            }
            let api = Api::new(&token);
            let cover = api.likes_cover(&uid).map(|c| crate::api::pic(&c, 720)).unwrap_or_default();
            let ids = match api.liked_ids(&uid) {
                Ok(v) => v,
                Err(e) => {
                    let _ = tx.send(Event::Sub {
                        gen,
                        res: (LIKES_TITLE.to_string(), label, cover, true, true, Err(e)),
                    });
                    return;
                }
            };
            let mut first = true;
            for chunk in ids.chunks(SUB_CHUNK) {
                match api.tracks(chunk) {
                    Ok(tracks) => {
                        if first {
                            first = false;
                            let _ = tx.send(Event::Sub {
                                gen,
                                res: (LIKES_TITLE.to_string(), label.clone(), cover.clone(), true, true, Ok(tracks)),
                            });
                        } else {
                            let _ = tx.send(Event::SubAppend { gen, tracks });
                        }
                    }
                    Err(e) => {
                        if first {
                            let _ = tx.send(Event::Sub {
                                gen,
                                res: (LIKES_TITLE.to_string(), label.clone(), cover.clone(), true, true, Err(e)),
                            });
                            return;
                        }
                        break;
                    }
                }
            }
            if first {
                let _ = tx.send(Event::Sub {
                    gen,
                    res: (LIKES_TITLE.to_string(), label, cover, true, true, Ok(Vec::new())),
                });
            }
            let _ = tx.send(Event::SubDone { gen });
        });
        return;
    }
    std::thread::spawn(move || {
        let out = fetch_sub(&req, token.as_deref(), &uid);
        let _ = tx.send(Event::Sub { gen, res: out });
    });
}

/// Пересобирает окно строк под-экрана: model держит только tracks[start..start+SUB_WIN].
fn rebuild_sub_window(ui: &AppWindow, st: &mut State, start: usize) {
    let Some(sub) = &st.sub else { return };
    let len = sub.tracks.len();
    let start = start.min(len);
    let end = (start + SUB_WIN).min(len);
    let cur = cur_id(st);
    let (rows, urls) = build_rows(st, &sub.tracks[start..end], &cur);
    st.sub_urls = urls;
    st.sub_rows_model.set_vec(rows);
    st.sub_win_start = start;
    ui.set_sub_start(start as i32);
}

/// Подвигает окно строк под-экрана вслед за прокруткой (вызывается из таймера).
fn update_sub_window(ui: &AppWindow, st: &Rc<RefCell<State>>) {
    if !ui.get_sub_open() {
        return;
    }
    let mut s = st.borrow_mut();
    let Some(sub) = &s.sub else { return };
    let len = sub.tracks.len();
    if len <= SUB_WIN {
        if s.sub_win_start != 0 {
            rebuild_sub_window(ui, &mut s, 0);
        }
        return;
    }
    let scroll = ui.get_sub_scroll();
    let first = (((-scroll) - 412.0) / 76.0).floor() as i64;
    let first = first.clamp(0, (len - 1) as i64) as usize;
    let start = first.saturating_sub(5).min(len - SUB_WIN);
    let expected = (start + SUB_WIN).min(len) - start;
    if s.sub_win_start != start || s.sub_rows_model.row_count() != expected {
        rebuild_sub_window(ui, &mut s, start);
    }
}

fn fetch_artist(service: i32, id: &str, name: &str, token: Option<&str>) -> crate::api::Res<ArtistData> {
    match service {
        0 => {
            let token = token.ok_or_else(|| "Нет входа в Яндекс Музыку".to_string())?;
            let api = Api::new(token);
            let mut aid = id.trim().to_string();
            if aid.is_empty() {
                let found = api.search(name.trim(), "artist")?;
                aid = found
                    .artists
                    .first()
                    .map(|a| a.id.clone())
                    .ok_or_else(|| "Исполнитель не найден".to_string())?;
            }
            let full = api.artist_full(&aid)?;
            let cards: Vec<CardEntry> =
                full.studio.iter().chain(full.albums.iter()).filter_map(ya_card).collect();
            let sub = full.listeners.map(|l| format!("{} слушателей", l)).unwrap_or_default();
            let display = if full.name.trim().is_empty() { name.to_string() } else { full.name.clone() };
            Ok(ArtistData {
                id: if full.id.is_empty() { aid } else { full.id.clone() },
                name: display,
                sub,
                cover_url: full.cover.map(|c| crate::api::pic(&c, 520)).unwrap_or_default(),
                round: true,
                tracks: full.popular,
                cards,
                cards_title: "Альбомы".into(),
                can_wave: true,
            })
        }
        1 => {
            let mut uid = id.trim().to_string();
            if uid.is_empty() {
                uid = crate::sc::search_users(name.trim())
                    .ok()
                    .and_then(|v| v.first().map(|u| u.id.clone()))
                    .unwrap_or_default();
            }
            if uid.is_empty() {
                return Err("Не удалось открыть исполнителя".into());
            }
            let user = crate::sc::user(&uid).ok();
            let real_uid = user
                .as_ref()
                .map(|u| u.id.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| uid.clone());
            let tracks = crate::sc::user_tracks(&real_uid)?;
            let playlists = crate::sc::user_playlists(&real_uid).unwrap_or_default();
            let cards: Vec<CardEntry> = playlists.into_iter().map(|p| sc_playlist_card(p, 1)).collect();
            let display = user
                .as_ref()
                .map(|u| u.username.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    if name.trim().is_empty() { "Исполнитель".to_string() } else { name.to_string() }
                });
            let mut sub = String::new();
            if let Some(u) = &user {
                if u.followers > 0 {
                    sub.push_str(&format!("{} подписчиков", u.followers));
                }
                let cnt = u.track_count.max(tracks.len() as u64);
                if cnt > 0 {
                    if !sub.is_empty() {
                        sub.push_str(" · ");
                    }
                    sub.push_str(&format!("{} треков", cnt));
                }
            }
            let cards_title = if cards.is_empty() { String::new() } else { "Плейлисты".to_string() };
            let cover_url = user.map(|u| u.avatar).unwrap_or_default();
            Ok(ArtistData {
                id: real_uid,
                name: display,
                sub,
                cover_url,
                round: true,
                tracks,
                cards,
                cards_title,
                can_wave: false,
            })
        }
        2 => {
            let id = id.trim();
            if id.is_empty() {
                return Err("Не удалось открыть исполнителя".into());
            }
            let l = crate::yt::artist(id)?;
            let display = if l.title.trim().is_empty() { name.to_string() } else { l.title };
            Ok(ArtistData {
                id: id.to_string(),
                name: display,
                sub: l.subtitle,
                cover_url: l.cover.trim().to_string(),
                round: false,
                tracks: l.tracks,
                cards: Vec::new(),
                cards_title: String::new(),
                can_wave: false,
            })
        }
        3 => {
            let display = {
                let n = name.trim();
                if n.is_empty() {
                    let u = crate::vk::user();
                    if u.name.trim().is_empty() { "Исполнитель".to_string() } else { u.name }
                } else {
                    n.to_string()
                }
            };
            let pid = id.trim().strip_prefix("vk:").unwrap_or(id.trim());
            let pid_opt = if pid.is_empty() { None } else { Some(pid) };
            let tracks = crate::vk::artist_tracks(&display, pid_opt)?;
            let mut photo = String::new();
            if let Some(p) = pid_opt.and_then(|p| crate::vk::artist_photo(p)) {
                photo = p;
            } else if let Some(p) = crate::vk::artist_photo(&display) {
                photo = p;
            }
            Ok(ArtistData {
                id: display.clone(),
                name: display,
                sub: String::new(),
                cover_url: photo,
                round: true,
                tracks,
                cards: Vec::new(),
                cards_title: String::new(),
                can_wave: false,
            })
        }
        _ => Err("Неизвестный сервис".into()),
    }
}

fn open_artist(ui: &AppWindow, st: &mut State, tx: &Sender<Event>, service: i32, id: String, name: String) {
    st.artist_gen += 1;
    let gen = st.artist_gen;
    st.artist = None;
    st.artist_cover_url.clear();
    st.artist_model.set_vec(Vec::<MRow>::new());
    st.artist_urls.clear();
    st.artist_cards_model.set_vec(Vec::<MCard>::new());
    st.artist_cards_urls.clear();
    ui.set_artist_open(true);
    ui.set_artist_busy(true);
    ui.set_artist_name(name.clone().into());
    ui.set_artist_sub(SharedString::new());
    ui.set_artist_cover(Image::default());
    ui.set_artist_round(service != 2);
    ui.set_artist_cards_title(SharedString::new());
    ui.set_artist_can_wave(false);
    ui.set_artist_can_play(false);
    let tx = tx.clone();
    let token = st.cfg.token.clone();
    std::thread::spawn(move || {
        let res = fetch_artist(service, &id, &name, token.as_deref());
        let _ = tx.send(Event::Artist { gen, res });
    });
}

fn open_artist_by_track(ui: &AppWindow, st: &mut State, tx: &Sender<Event>, t: &Track) {
    let service = if t.id.starts_with("sc:") {
        1
    } else if t.id.starts_with("yt:") {
        2
    } else if t.id.starts_with("vk:") {
        3
    } else {
        0
    };
    let mut list: Vec<(i32, String, String)> = Vec::new();
    for a in &t.artist_list {
        let id = a.id.trim().to_string();
        let name = a.name.trim().to_string();
        if id.is_empty() && name.is_empty() {
            continue;
        }
        if service == 2 && id.is_empty() {
            continue;
        }
        list.push((service, id, name));
    }
    if list.is_empty() {
        let name = t.artists.trim().to_string();
        if name.is_empty() || service == 2 {
            say(st, "Не удалось открыть исполнителя");
            return;
        }
        list.push((service, String::new(), name));
    }
    // Несколько исполнителей — сначала даём выбрать, кого открыть.
    if list.len() > 1 {
        let names: Vec<String> = list.iter().map(|(_, _, n)| n.clone()).collect();
        st.artist_pick = list;
        ui.set_artists_pick(string_model(names));
        ui.set_artists_pick_open(true);
        return;
    }
    let (svc, id, name) = list.remove(0);
    open_artist(ui, st, tx, svc, id, name);
}

fn open_card_target(ui: &AppWindow, st: &mut State, tx: &Sender<Event>, target: CardTarget) {
    match target {
        CardTarget::Likes => {
            let svc = st.service;
            start_sub(ui, st, tx, SubRequest::Likes(svc));
        }
        CardTarget::YaPlaylist(uid, kind) => start_sub(ui, st, tx, SubRequest::YaPlaylist { uid, kind }),
        CardTarget::YaAlbum(id) => start_sub(ui, st, tx, SubRequest::YaAlbum(id)),
        CardTarget::ScPlaylist(id) => start_sub(ui, st, tx, SubRequest::Sc(id)),
        CardTarget::YtPlaylist(id) => start_sub(ui, st, tx, SubRequest::Yt(id)),
        CardTarget::VkPlaylist(id) => start_sub(ui, st, tx, SubRequest::Vk(id)),
        CardTarget::Artist { service, id, name } => open_artist(ui, st, tx, service, id, name),
    }
}

fn switch_service(ui: &AppWindow, st: &mut State, tx: &Sender<Event>, svc: i32) {
    if !(0..=3).contains(&svc) || svc == st.service || !service_enabled(&st.cfg, svc) {
        return;
    }
    if st.service == 3 {
        crate::vk::cancel_login();
        st.vk_gen += 1;
        st.vk_url.clear();
    }
    crate::sc::set_last_service(svc);
    st.return_player = false;
    st.return_artist = false;
    ui.set_artists_pick_open(false);
    st.service = svc;
    st.tab = 0;
    st.sheet_open = false;
    st.service_error = None;
    ui.set_service(svc);
    ui.set_sheet_open(false);
    ui.set_tab(0);
    ui.set_page_error(SharedString::new());
    ui.set_vk_busy(false);
    ui.set_vk_code_required(false);
    ui.set_vk_status(SharedString::new());
    ui.set_vk_error(SharedString::new());
    ui.set_sc_busy(false);
    ui.set_sc_error(SharedString::new());
    close_sub_ui(ui, st);
    close_artist_ui(ui, st);
    close_lyrics_ui(ui, st);
    ui.set_more_open(false);
    reset_home(ui, st);
    reset_coll(ui, st);
    st.chip_gen += 1;
    st.wave_gen += 1;
    st.search_tab = 0;
    st.search_last_query.clear();
    ui.set_search_query(SharedString::new());
    ui.set_search_tab(0);
    ui.set_search_tabs(string_model(search_tabs_for(svc).iter().map(|s| s.to_string())));
    ui.set_search_cards_round(false);
    clear_search(ui, st);
    load_tab(ui, st, tx);
}

fn vk_login_start(ui: &AppWindow, st: &mut State, tx: &Sender<Event>) {
    st.vk_gen += 1;
    let my = st.vk_gen;
    st.vk_url.clear();
    ui.set_vk_busy(true);
    ui.set_vk_error(SharedString::new());
    ui.set_vk_code(SharedString::new());
    ui.set_vk_code_required(false);
    ui.set_vk_status("Готовим вход…".into());
    let tx = tx.clone();
    std::thread::spawn(move || {
        let (gen, url) = match crate::vk::begin_login() {
            Ok(v) => v,
            Err(e) => {
                let _ = tx.send(Event::VkFailed { gen: my, message: e });
                return;
            }
        };
        let _ = tx.send(Event::VkOpen { gen: my, url });
        let mut code_shown = false;
        loop {
            if !crate::vk::is_pending(gen) {
                let _ = tx.send(Event::VkFailed { gen: my, message: "Ожидание входа остановлено".into() });
                return;
            }
            match crate::vk::poll_login(gen) {
                Ok(crate::vk::LoginPoll::Waiting) => std::thread::sleep(Duration::from_millis(3000)),
                Ok(crate::vk::LoginPoll::CodeRequired) => {
                    if !code_shown {
                        code_shown = true;
                        let _ = tx.send(Event::VkCodeRequired { gen: my });
                    }
                    match crate::vk::wait_code(gen, Duration::from_secs(120)) {
                        Some(code) => {
                            code_shown = false;
                            match crate::vk::validate_code(gen, &code) {
                                Ok(()) => {
                                    let _ = tx.send(Event::VkCodeAccepted { gen: my });
                                }
                                Err(e) => {
                                    let _ = tx.send(Event::VkError { gen: my, message: e });
                                }
                            }
                        }
                        None => {
                            if crate::vk::is_pending(gen) {
                                crate::vk::cancel_login();
                            }
                            let _ = tx.send(Event::VkFailed {
                                gen: my,
                                message: "Код не введён — нажмите «Войти через ВКонтакте» ещё раз".into(),
                            });
                            return;
                        }
                    }
                }
                Ok(crate::vk::LoginPoll::Done) => {
                    let _ = tx.send(Event::VkDone { gen: my });
                    return;
                }
                Err(e) => {
                    let _ = tx.send(Event::VkFailed { gen: my, message: e });
                    return;
                }
            }
        }
    });
}

fn sc_url_submit(ui: &AppWindow, st: &mut State, tx: &Sender<Event>, url: &str) {
    let url = url.trim().to_string();
    if url.is_empty() {
        ui.set_sc_error("Вставьте адрес страницы из браузера".into());
        return;
    }
    st.sc_gen += 1;
    let gen = st.sc_gen;
    let tx = tx.clone();
    ui.set_sc_busy(true);
    ui.set_sc_error(SharedString::new());
    std::thread::spawn(move || {
        let res = crate::sc::login_with_url(&url);
        let _ = tx.send(Event::ScLogin { gen, res });
    });
}

/// Лайк/дизлайк трека не-яндексового сервиса (SC/YT/VK) в фоне.
fn set_like_async(tx: &Sender<Event>, t: Track, liked: bool) {
    let tx = tx.clone();
    std::thread::spawn(move || {
        let is_yt = t.id.starts_with("yt:");
        let is_vk = t.id.starts_with("vk:");
        let res: crate::api::Res<()> = if is_yt {
            match crate::yt::set_like(&t.id, liked) {
                Ok(()) => {
                    crate::sc::set_local_like(&t, liked);
                    Ok(())
                }
                Err(e) => Err(e),
            }
        } else if is_vk {
            match crate::vk::set_like(&t, liked) {
                Ok(()) => {
                    crate::sc::set_local_like(&t, liked);
                    Ok(())
                }
                Err(e) => Err(e),
            }
        } else {
            crate::sc::set_like(&t, liked)
        };
        let _ = tx.send(Event::LikeDone { err: res.err() });
    });
}

/// Лайк трека: Яндекс — через плеер, остальные сервисы — напрямую, как в десктопном sc_toggle_like.
fn toggle_like_track(st: &Rc<RefCell<State>>, tx: &Sender<Event>, t: Track) {
    let id = t.id.clone();
    if !is_yandex_id(&id) {
        let liked = !crate::sc::is_liked(&id);
        set_like_async(tx, t, liked);
        return;
    }
    let s = st.borrow();
    s.player.send(Cmd::LikeTrack(t));
}

fn lyrics_from(track_id: &str, l: crate::api::Lyrics) -> LyricsData {
    if !l.synced.is_empty() {
        let mut lines = Vec::with_capacity(l.synced.len());
        let mut synced = Vec::with_capacity(l.synced.len());
        for (i, s) in l.synced.iter().enumerate() {
            let to = s
                .to
                .unwrap_or_else(|| l.synced.get(i + 1).map(|n| n.from).unwrap_or(1.0e9));
            lines.push(s.text.clone());
            synced.push((s.from, to));
        }
        LyricsData { track_id: track_id.to_string(), lines, synced, plain: false, source: l.source }
    } else {
        LyricsData { track_id: track_id.to_string(), lines: l.text, synced: Vec::new(), plain: true, source: l.source }
    }
}

fn fetch_lyrics(t: &Track, token: Option<&str>) -> crate::api::Res<LyricsData> {
    if t.id.starts_with("yt:") {
        let raw = t.id.strip_prefix("yt:").unwrap_or(&t.id);
        return crate::yt::caption_lyrics(raw)
            .map(|l| lyrics_from(&t.id, l))
            .ok_or_else(|| "Текст не найден".to_string());
    }
    let public = || {
        crate::anticensor::public_lyrics(t)
            .or_else(|| crate::anticensor::public_lyrics_any(t))
            .map(|l| lyrics_from(&t.id, l))
    };
    if t.id.starts_with("sc:") || t.id.starts_with("vk:") {
        return public().ok_or_else(|| "Текст не найден".to_string());
    }
    match token {
        Some(tk) => {
            let res = Api::new(tk).lyrics(t);
            match res {
                Ok(l) if !l.synced.is_empty() || !l.text.is_empty() => Ok(lyrics_from(&t.id, l)),
                _ => public().ok_or_else(|| "Текст не найден".to_string()),
            }
        }
        None => public().ok_or_else(|| "Нет входа в Яндекс Музыку".to_string()),
    }
}

fn lyrics_request(ui: &AppWindow, st: &mut State, tx: &Sender<Event>) {
    let Some(t) = st.player.state().track else {
        st.lyrics_busy = false;
        ui.set_lyrics_busy(false);
        return;
    };
    st.lyrics_gen += 1;
    let gen = st.lyrics_gen;
    st.lyrics_busy = true;
    st.lyrics_pending = t.id.clone();
    ui.set_lyrics_busy(true);
    ui.set_lyrics_error(SharedString::new());
    ui.set_lyrics_source(SharedString::new());
    ui.set_lyrics_lines(string_model(Vec::<String>::new()));
    set_int(&mut st.cache.lyrics_current, -1, |v| ui.set_lyrics_current(v));
    let tx = tx.clone();
    let token = st.cfg.token.clone();
    std::thread::spawn(move || {
        let res = fetch_lyrics(&t, token.as_deref());
        let _ = tx.send(Event::Lyrics { gen, res });
    });
}

fn update_check_start(ui: &AppWindow, st: &mut State, tx: &Sender<Event>) {
    if st.update_busy {
        return;
    }
    st.update_busy = true;
    st.update_gen += 1;
    let gen = st.update_gen;
    st.update_state = 1;
    st.update_msg.clear();
    ui.set_update_state(1);
    ui.set_update_message(SharedString::new());
    let tx = tx.clone();
    std::thread::spawn(move || {
        let res = crate::update::check();
        let _ = tx.send(Event::UpdateChecked { gen, res });
    });
}

fn submit_search(ui: &AppWindow, st: &mut State, tx: &Sender<Event>) {
    let q = st.search_last_query.trim().to_string();
    let gen = st.search_gen.fetch_add(1, Ordering::Relaxed) + 1;
    st.search_tracks.clear();
    st.search_cards.clear();
    st.search_rows_model.set_vec(Vec::<MRow>::new());
    st.search_cards_model.set_vec(Vec::<MCard>::new());
    st.search_rows_urls.clear();
    st.search_cards_urls.clear();
    if q.is_empty() {
        ui.set_search_busy(false);
        ui.set_search_status(SharedString::new());
        return;
    }
    let service = st.service;
    let tab = st.search_tab;
    let round = matches!((service, tab), (0, 1) | (1, 2));
    ui.set_search_busy(true);
    ui.set_search_status("Загружаем…".into());
    let tx = tx.clone();
    let token = st.cfg.token.clone();
    let search_gen = st.search_gen.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(350));
        if search_gen.load(Ordering::Relaxed) != gen {
            return;
        }
        let res = search_fetch(service, tab, &q, token.as_deref());
        let _ = tx.send(Event::Search { gen, tab, round, res });
    });
}

fn search_fetch(service: i32, tab: i32, q: &str, token: Option<&str>) -> crate::api::Res<SearchData> {
    match service {
        0 => {
            let token = token.ok_or_else(|| "Нет входа в Яндекс Музыку".to_string())?;
            let api = Api::new(token);
            match tab {
                0 => Ok(SearchData::Tracks(api.search(q, "all")?.tracks)),
                1 => Ok(SearchData::Cards(
                    api.search(q, "artist")?
                        .artists
                        .into_iter()
                        .map(|a| {
                            let name = a.name.clone();
                            CardEntry {
                                title: a.name,
                                subtitle: "Исполнитель".into(),
                                cover: a.cover.map(|c| crate::api::pic(&c, 320)),
                                round: true,
                                target: CardTarget::Artist { service: 0, id: a.id, name },
                            }
                        })
                        .collect(),
                )),
                2 => Ok(SearchData::Cards(
                    api.search(q, "album")?
                        .albums
                        .into_iter()
                        .map(|al| CardEntry {
                            title: al.title,
                            subtitle: al.artists,
                            cover: al.cover.map(|c| crate::api::pic(&c, 320)),
                            round: false,
                            target: CardTarget::YaAlbum(al.id),
                        })
                        .collect(),
                )),
                3 => Ok(SearchData::Cards(
                    api.search(q, "playlist")?
                        .playlists
                        .into_iter()
                        .map(|p| CardEntry {
                            title: p.title,
                            subtitle: p.owner,
                            cover: p.covers.first().map(|c| crate::api::pic(c, 320)),
                            round: false,
                            target: CardTarget::YaPlaylist(p.uid, p.kind),
                        })
                        .collect(),
                )),
                _ => Err("Неизвестная вкладка поиска".into()),
            }
        }
        1 => match tab {
            0 => Ok(SearchData::Tracks(crate::sc::search(q)?.tracks)),
            1 => Ok(SearchData::Cards(
                crate::sc::search_playlists(q)?.into_iter().map(|p| sc_playlist_card(p, 1)).collect(),
            )),
            2 => Ok(SearchData::Cards(
                crate::sc::search_users(q)?
                    .into_iter()
                    .map(|u| {
                        let name = if u.username.trim().is_empty() { "Исполнитель".to_string() } else { u.username };
                        CardEntry {
                            title: name.clone(),
                            subtitle: "Исполнитель".into(),
                            cover: if u.avatar.trim().is_empty() { None } else { Some(u.avatar.clone()) },
                            round: true,
                            target: CardTarget::Artist { service: 1, id: u.id, name },
                        }
                    })
                    .collect(),
            )),
            _ => Err("Неизвестная вкладка поиска".into()),
        },
        2 => match tab {
            0 => Ok(SearchData::Tracks(crate::yt::search(q, 40)?)),
            1 => Ok(SearchData::Cards(crate::yt::search_playlists(q)?.into_iter().map(yt_card).collect())),
            _ => Err("Неизвестная вкладка поиска".into()),
        },
        3 => match tab {
            0 => Ok(SearchData::Tracks(crate::vk::search(q)?)),
            1 => {
                let ql = q.to_lowercase();
                let cards = crate::vk::playlists()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|p| p.title.to_lowercase().contains(&ql))
                    .map(|p| sc_playlist_card(p, 3))
                    .collect();
                Ok(SearchData::Cards(cards))
            }
            _ => Err("Неизвестная вкладка поиска".into()),
        },
        _ => Err("Неизвестный сервис".into()),
    }
}

fn sync_player(ui: &AppWindow, state: &Rc<RefCell<State>>, tx: &Sender<Event>) {
    let mut st = state.borrow_mut();
    let s = st.player.state();
    let ready = s.status == Status::Ready;
    set_bool(&mut st.cache.logged_in, ready, |v| ui.set_logged_in(v));
    set_bool(&mut st.cache.vk_logged_in, crate::vk::is_logged_in(), |v| ui.set_vk_logged_in(v));
    set_bool(&mut st.cache.sc_logged_in, crate::sc::is_logged_in(), |v| ui.set_sc_logged_in(v));
    set_bool(&mut st.cache.yt_logged_in, crate::yt::logged_in(), |v| ui.set_yt_logged_in(v));

    let svc = st.service;
    let (name, sub) = match svc {
        1 => {
            if crate::sc::is_logged_in() {
                let n = crate::sc::session()
                    .map(|x| if x.username.trim().is_empty() { "SoundCloud".to_string() } else { x.username })
                    .unwrap_or_else(|| "SoundCloud".into());
                (n, "SoundCloud".to_string())
            } else {
                ("SoundCloud".to_string(), "Войдите, чтобы слушать".to_string())
            }
        }
        2 => {
            if crate::yt::logged_in() {
                let n = crate::yt::stored_name();
                (if n.trim().is_empty() { "YouTube Music".to_string() } else { n }, "YouTube Music".to_string())
            } else {
                ("YouTube Music".to_string(), "Войдите, чтобы слушать".to_string())
            }
        }
        3 => {
            if crate::vk::is_logged_in() {
                let n = crate::vk::user().name;
                (if n.trim().is_empty() { "ВКонтакте".to_string() } else { n }, "VK Музыка".to_string())
            } else {
                ("ВКонтакте".to_string(), "Войдите, чтобы слушать".to_string())
            }
        }
        _ => {
            if ready {
                (s.login.clone(), if s.has_plus { format!("Яндекс Плюс · {}", s.login) } else { format!("ID {}", s.uid) })
            } else {
                ("Яндекс Музыка".to_string(), "Войдите, чтобы слушать".to_string())
            }
        }
    };
    set_str(&mut st.cache.account_name, name, |v| ui.set_account_name(v));
    set_str(&mut st.cache.account_sub, sub, |v| ui.set_account_sub(v));

    let track = s.track.clone();
    let has_track = track.is_some();
    set_bool(&mut st.cache.has_track, has_track, |v| ui.set_has_track(v));
    let wave_started = svc == 0 && has_track && is_wave_source(&s.source);
    set_bool(&mut st.cache.wave_started, wave_started, |v| ui.set_wave_started(v));
    set_bool(&mut st.cache.wave_mode, wave_started && is_wave_mode(&s.source), |v| ui.set_wave_mode(v));
    set_str(&mut st.cache.wave_title, wave_title(&s.source), |v| ui.set_wave_title(v));
    let artist = if wave_started { track.as_ref().map(|t| t.artists.clone()).unwrap_or_default() } else { String::new() };
    set_str(&mut st.cache.wave_artist, artist, |v| ui.set_wave_artist(v));
    set_str(&mut st.cache.source_title, source_title(&s.source), |v| ui.set_player_source(v));

    let mut track_changed = false;
    if let Some(t) = &track {
        set_str(&mut st.cache.track_title, t.title.clone(), |v| ui.set_track_title(v));
        set_str(&mut st.cache.track_version, t.version.clone(), |v| ui.set_track_version(v));
        set_str(&mut st.cache.track_artists, t.artists.clone(), |v| ui.set_track_artists(v));
        set_bool(&mut st.cache.track_explicit, t.explicit, |v| ui.set_track_explicit(v));
        let yandex = is_yandex_id(&t.id);
        set_bool(&mut st.cache.has_track_wave, yandex, |v| ui.set_has_track_wave(v));
        if st.cur_track_id != t.id {
            st.cur_track_id = t.id.clone();
            track_changed = true;
            sync_all_row_flags(&st);
        }
        let url = t.cover_url(900).unwrap_or_default();
        if url != st.track_cover_url {
            st.track_cover_url = url.clone();
            st.track_bg_url = url.clone();
            if url.is_empty() {
                ui.set_cover(Image::default());
                ui.set_player_bg(slint::Color::from_rgb_u8(31, 31, 31));
                ui.set_home_bg(slint::Color::from_rgb_u8(16, 16, 20));
            } else {
                let img = cover_for(&st, &url, 900);
                ui.set_cover(img);
                request_bg(&st, &url);
            }
        }
    } else {
        if !st.cur_track_id.is_empty() {
            st.cur_track_id.clear();
            track_changed = true;
            sync_all_row_flags(&st);
            st.track_cover_url.clear();
            st.track_bg_url.clear();
            ui.set_player_bg(slint::Color::from_rgb_u8(31, 31, 31));
            ui.set_home_bg(slint::Color::from_rgb_u8(16, 16, 20));
        }
        ui.set_cover(Image::default());
        set_bool(&mut st.cache.has_track_wave, false, |v| ui.set_has_track_wave(v));
    }

    if st.lyrics_open && track_changed {
        if st.cur_track_id.is_empty() {
            st.lyrics_busy = false;
            st.lyrics_gen += 1;
            st.lyrics_pending.clear();
            ui.set_lyrics_busy(false);
            ui.set_lyrics_lines(string_model(Vec::<String>::new()));
            ui.set_lyrics_source(SharedString::new());
            set_int(&mut st.cache.lyrics_current, -1, |v| ui.set_lyrics_current(v));
        } else if st.lyrics.as_ref().map(|l| l.track_id != st.cur_track_id).unwrap_or(true) {
            lyrics_request(ui, &mut st, tx);
        }
    }
    if st.lyrics_open {
        let mut idx_opt: Option<i32> = None;
        if let Some(l) = &st.lyrics {
            if l.track_id == st.cur_track_id {
                if !l.plain && !l.synced.is_empty() {
                    let pos = s.position;
                    let idx = l
                        .synced
                        .iter()
                        .position(|(f, t)| pos >= *f && pos < *t)
                        .or_else(|| l.synced.iter().rposition(|(f, _)| pos >= *f))
                        .unwrap_or(0) as i32;
                    idx_opt = Some(idx);
                } else if l.plain {
                    idx_opt = Some(-1);
                }
            }
        }
        if let Some(idx) = idx_opt {
            set_int(&mut st.cache.lyrics_current, idx, |v| ui.set_lyrics_current(v));
        }
    }

    let liked = track.as_ref().map(|t| track_liked(&st, &t.id)).unwrap_or(false);
    set_bool(&mut st.cache.track_liked, liked, |v| ui.set_track_liked(v));
    set_bool(&mut st.cache.playing, s.playing, |v| ui.set_playing(v));
    set_bool(&mut st.cache.loading, s.loading, |v| ui.set_loading(v));
    let dur = if s.duration > 0.0 {
        s.duration
    } else {
        track.as_ref().map(|t| t.duration_ms as f32 / 1000.0).unwrap_or(0.0)
    };
    // Толкаем прогресс только при заметном сдвиге (>= 0.4% шкалы): иначе полная перерисовка 5 раз/с.
    let p = if dur > 0.0 { (s.position / dur).clamp(0.0, 1.0) } else { 0.0 };
    if (p - st.cache.progress).abs() >= 0.004 || (p == 1.0 && st.cache.progress < 1.0) {
        ui.set_progress(p);
        st.cache.progress = p;
    }
    set_str(&mut st.cache.pos_text, fmt_time(s.position), |v| ui.set_pos_text(v));
    set_str(&mut st.cache.dur_text, fmt_time(dur), |v| ui.set_dur_text(v));
    let repeat_mode = match s.repeat {
        Repeat::Off => 0,
        Repeat::All => 1,
        Repeat::One => 2,
    };
    set_int(&mut st.cache.repeat_mode, repeat_mode, |v| ui.set_repeat_mode(v));
    set_bool(&mut st.cache.shuffle, s.shuffle, |v| ui.set_shuffle(v));
    let sub_playing = sub_contains_current(&st);
    set_bool(&mut st.cache.sub_playing, sub_playing, |v| ui.set_sub_playing(v));

    if st.likes_rev != s.likes_revision {
        st.likes_rev = s.likes_revision;
        sync_all_row_flags(&st);
    }

    let mut err = String::new();
    if let Some((m, at)) = &s.error {
        if at.elapsed() < Duration::from_secs(10) {
            err = m.clone();
        }
    }
    if err.is_empty() {
        if let Some((m, at)) = &st.service_error {
            if at.elapsed() < Duration::from_secs(10) {
                err = m.clone();
            }
        }
    }
    set_str(&mut st.cache.error_text, err, |v| ui.set_error_text(v));

    let toast = match &st.toast {
        Some((m, at)) if at.elapsed() < Duration::from_secs(3) => m.clone(),
        _ => String::new(),
    };
    set_str(&mut st.cache.toast_text, toast, |v| ui.set_toast_text(v));

    if let Some(at) = st.login_copied_at {
        if at.elapsed() >= Duration::from_secs(2) {
            st.login_copied_at = None;
            ui.set_login_copied(false);
        }
    }
}

fn process_events(ui: &AppWindow, state: &Rc<RefCell<State>>, rx: &std::sync::mpsc::Receiver<Event>, tx: &Sender<Event>) {
    while let Ok(ev) = rx.try_recv() {
        match ev {
            Event::LoginCode { gen, code } => {
                let st = state.borrow();
                if st.login_gen != gen {
                    continue;
                }
                ui.set_login_code(code.into());
                ui.set_login_busy(false);
                ui.set_login_error(SharedString::new());
                ui.set_login_copied(false);
            }
            Event::LoginFailed { gen, message } => {
                let st = state.borrow();
                if st.login_gen != gen {
                    continue;
                }
                ui.set_login_busy(false);
                ui.set_login_code(SharedString::new());
                ui.set_login_error(message.into());
            }
            Event::LoginNeedsCode { gen } => {
                let st = state.borrow();
                if st.login_gen != gen {
                    continue;
                }
                ui.set_login_busy(false);
                ui.set_login_code(SharedString::new());
                ui.set_login_error("Сессия не принята — войдите заново".into());
                state.borrow_mut().cfg.forget_login();
            }
            Event::LoginDone { gen, cfg, sealed, account } => {
                let mut st = state.borrow_mut();
                if st.login_gen != gen {
                    continue;
                }
                finish_login(ui, &mut st, tx, cfg, sealed, account);
            }
            Event::Revoked => {
                let _ = crate::config::log("Android: токен отозван".to_string());
            }
            Event::Wheel { res } => {
                let mut st = state.borrow_mut();
                st.wheel_loading = false;
                match res {
                    Ok(items) => {
                        st.wheel = items;
                        st.wheel_center = st
                            .wheel
                            .iter()
                            .position(|w| w.name.to_lowercase().contains("волна"))
                            .unwrap_or(0) as i32;
                        ui.set_wheel_center(st.wheel_center);
                        refresh_wheel(&mut st);
                        ui.set_status_text(SharedString::new());
                    }
                    Err(e) => {
                        let _ = crate::config::log(format!("Android: колесо волны: {e}"));
                        ui.set_status_text("Не удалось загрузить волну".into());
                    }
                }
            }
            Event::Home { gen, service, res } => {
                let mut st = state.borrow_mut();
                if st.home_gen != gen || st.service != service {
                    continue;
                }
                st.home_loading = false;
                match res {
                    Ok(HomeData::Rows(tracks)) => {
                        let cur = cur_id(&st);
                        let (rows, urls) = build_rows(&st, &tracks, &cur);
                        st.home_urls = urls;
                        st.home_tracks = tracks;
                        st.home_model.set_vec(rows);
                        st.home_loaded = true;
                        st.home_sub.clear();
                        ui.set_home_sub(SharedString::new());
                        ui.set_page_error(SharedString::new());
                    }
                    Ok(HomeData::Cards(cards)) => {
                        let empty = cards.is_empty();
                        let (v, urls) = build_cards(&st, &cards, 320);
                        st.home_cards_urls = urls;
                        st.home_cards = cards;
                        st.home_cards_model.set_vec(v);
                        st.home_loaded = true;
                        let sub = if empty { "Ничего не найдено".to_string() } else { String::new() };
                        st.home_sub = sub.clone();
                        ui.set_home_sub(sub.into());
                    }
                    Err(e) => {
                        let _ = crate::config::log(format!("Android: главная ({service}): {e}"));
                        let msg = format!("Не удалось загрузить: {e}");
                        st.home_sub = msg.clone();
                        ui.set_home_sub(msg.clone().into());
                        ui.set_page_error(msg.into());
                        say(&mut st, "Не удалось загрузить главную");
                    }
                }
            }
            Event::Chip { gen, title, res } => {
                let mut st = state.borrow_mut();
                if st.chip_gen != gen || st.service != 1 {
                    continue;
                }
                match res {
                    Ok(tracks) if !tracks.is_empty() => {
                        let cur = cur_id(&st);
                        let (rows, urls) = build_rows(&st, &tracks, &cur);
                        st.home_urls = urls;
                        st.home_tracks = tracks;
                        st.home_model.set_vec(rows);
                        st.home_loaded = true;
                        ui.set_page_error(SharedString::new());
                        play_list(&st.player, &st.home_tracks, 0, ListKind::Tracks, "sc-genre", &title);
                    }
                    Ok(_) => {
                        ui.set_home_sub("Ничего не найдено".into());
                    }
                    Err(e) => {
                        let _ = crate::config::log(format!("Android: жанр {title}: {e}"));
                        ui.set_home_sub(format!("Не удалось загрузить: {e}").into());
                    }
                }
            }
            Event::ScWave { gen, res } => {
                let mut st = state.borrow_mut();
                if st.wave_gen != gen || st.service != 1 {
                    continue;
                }
                match res {
                    Ok(tracks) if !tracks.is_empty() => {
                        ui.set_status_text(SharedString::new());
                        st.player.send(Cmd::PlayList {
                            source: Source::List { kind: ListKind::Tracks, id: "sc-wave".into(), title: "Моя волна".into() },
                            tracks: tracks.into(),
                            start: 0,
                            selected: true,
                            after: After::Loop,
                        });
                    }
                    Ok(_) => {
                        ui.set_status_text("Не удалось собрать волну".into());
                    }
                    Err(e) => {
                        let _ = crate::config::log(format!("Android: волна SoundCloud: {e}"));
                        ui.set_status_text("Не удалось собрать волну".into());
                        say(&mut st, "Не удалось собрать «Моя волна»");
                    }
                }
            }
            Event::Coll { gen, service, res } => {
                let mut st = state.borrow_mut();
                if st.coll_gen != gen || st.service != service {
                    continue;
                }
                st.coll_busy = false;
                ui.set_cards_busy(false);
                match res {
                    Ok(data) => {
                        st.coll_artists_open = data.artists_open;
                        st.coll_cards_title = data.cards_title.clone();
                        st.coll_likes_cover_url = data.likes_cover.trim().to_string();
                        ui.set_coll_likes_title(data.likes_title.clone().into());
                        ui.set_coll_likes_sub(data.likes_sub.clone().into());
                        ui.set_coll_artists_title(data.artists_title.clone().into());
                        ui.set_coll_cards_title(data.cards_title.clone().into());
                        ui.set_coll_artists_open(data.artists_open);
                        let img = cover_for(&st, &st.coll_likes_cover_url, 520);
                        ui.set_coll_likes_cover(img);
                        let (a, aurls) = build_cards(&st, &data.artists, 320);
                        st.coll_artists_urls = aurls;
                        st.coll_artists = data.artists;
                        st.coll_artists_model.set_vec(a);
                        let (c, curls) = build_cards(&st, &data.cards, 320);
                        st.coll_cards_urls = curls;
                        st.coll_cards = data.cards;
                        st.coll_cards_model.set_vec(c);
                        st.coll_loaded = true;
                        ui.set_page_error(SharedString::new());
                    }
                    Err(e) => {
                        let _ = crate::config::log(format!("Android: коллекция ({service}): {e}"));
                        let msg = format!("Не удалось загрузить коллекцию: {e}");
                        ui.set_page_error(msg.clone().into());
                        st.service_error = Some((msg, Instant::now()));
                    }
                }
            }
            Event::Sub { gen, res } => {
                let mut st = state.borrow_mut();
                if st.sub_gen != gen {
                    continue;
                }
                let (title, subtitle, cover_url, round, can_wave, outcome) = res;
                ui.set_sub_busy(false);
                ui.set_sub_round(round);
                ui.set_sub_can_wave(can_wave);
                match outcome {
                    Ok(tracks) => {
                        let focus = st.sub_focus_track.take();
                        let count = tracks.len();
                        ui.set_sub_title(title.clone().into());
                        ui.set_sub_subtitle(subtitle.into());
                        st.sub = Some(SubList { title, cover_url: cover_url.clone(), tracks, can_wave });
                        let img = cover_for(&st, &cover_url, 720);
                        ui.set_sub_cover(img);
                        st.sub_count = count;
                        ui.set_sub_count(count as i32);
                        let mut start = 0usize;
                        let mut scroll: Option<f32> = None;
                        if let Some(fid) = focus {
                            if let Some(i) = st
                                .sub
                                .as_ref()
                                .and_then(|s| s.tracks.iter().position(|t| t.id == fid))
                            {
                                start = i.saturating_sub(5);
                                scroll = Some(-((412 + i as i32 * 76 - 120).max(0)) as f32);
                            }
                        }
                        rebuild_sub_window(ui, &mut st, start);
                        if let Some(y) = scroll {
                            ui.set_sub_scroll(y);
                        }
                        ui.set_sub_playing(sub_contains_current(&st));
                    }
                    Err(e) => {
                        let _ = crate::config::log(format!("Android: плейлист: {e}"));
                        ui.set_sub_title("Ошибка".into());
                        ui.set_sub_subtitle(format!("Не удалось загрузить: {e}").into());
                    }
                }
            }
            Event::SubAppend { gen, tracks } => {
                let mut st = state.borrow_mut();
                if st.sub_gen != gen || tracks.is_empty() {
                    continue;
                }
                if let Some(sub) = st.sub.as_mut() {
                    sub.tracks.extend(tracks);
                    st.sub_count = sub.tracks.len();
                    ui.set_sub_count(st.sub_count as i32);
                    ui.set_sub_playing(sub_contains_current(&st));
                }
            }
            Event::SubDone { gen } => {
                let st = state.borrow();
                if st.sub_gen != gen {
                    continue;
                }
                ui.set_sub_busy(false);
            }
            Event::CtxPlaylists { res } => {
                let mut st = state.borrow_mut();
                ui.set_ctx_pl_busy(false);
                match res {
                    Ok(list) => {
                        st.ctx_playlists = list;
                        let titles: Vec<String> = st.ctx_playlists.iter().map(|(t, _)| t.clone()).collect();
                        ui.set_ctx_playlists(string_model(titles));
                    }
                    Err(e) => {
                        st.ctx_playlists.clear();
                        ui.set_ctx_playlists(string_model(Vec::<String>::new()));
                        say(&mut st, format!("Не удалось получить плейлисты: {e}"));
                    }
                }
            }
            Event::CtxAddDone { res } => {
                let mut st = state.borrow_mut();
                match res {
                    Ok(()) => say(&mut st, "Добавлено в плейлист"),
                    Err(e) => say(&mut st, format!("Не удалось добавить: {e}")),
                }
            }
            Event::Artist { gen, res } => {
                let mut st = state.borrow_mut();
                if st.artist_gen != gen {
                    continue;
                }
                ui.set_artist_busy(false);
                match res {
                    Ok(data) => {
                        let svc = st.service;
                        st.artist_cover_url = data.cover_url.clone();
                        let img = cover_for(&st, &st.artist_cover_url, 520);
                        ui.set_artist_cover(img);
                        ui.set_artist_name(data.name.clone().into());
                        ui.set_artist_sub(data.sub.clone().into());
                        ui.set_artist_round(data.round);
                        ui.set_artist_cards_title(data.cards_title.clone().into());
                        ui.set_artist_can_wave(data.can_wave);
                        ui.set_artist_can_play(!data.tracks.is_empty());
                        let cur = cur_id(&st);
                        let (rows, urls) = build_rows(&st, &data.tracks, &cur);
                        st.artist_urls = urls;
                        st.artist_model.set_vec(rows);
                        let (cards, curls) = build_cards(&st, &data.cards, 320);
                        st.artist_cards_urls = curls;
                        st.artist_cards_model.set_vec(cards);
                        st.artist = Some(ArtistState {
                            service: svc,
                            id: data.id,
                            name: data.name,
                            tracks: data.tracks,
                            cards: data.cards,
                            can_wave: data.can_wave,
                        });
                    }
                    Err(e) => {
                        let _ = crate::config::log(format!("Android: исполнитель: {e}"));
                        st.artist = None;
                        ui.set_artist_sub(format!("Не удалось загрузить: {e}").into());
                        ui.set_artist_can_play(false);
                        ui.set_artist_can_wave(false);
                    }
                }
            }
            Event::Search { gen, tab, round, res } => {
                let mut st = state.borrow_mut();
                if st.search_gen.load(Ordering::Relaxed) != gen || st.search_tab != tab {
                    continue;
                }
                ui.set_search_busy(false);
                match res {
                    Ok(SearchData::Tracks(tracks)) => {
                        let empty = tracks.is_empty();
                        let cur = cur_id(&st);
                        let (rows, urls) = build_rows(&st, &tracks, &cur);
                        st.search_rows_urls = urls;
                        st.search_tracks = tracks;
                        st.search_rows_model.set_vec(rows);
                        ui.set_search_status(if empty { "Ничего не нашлось".into() } else { SharedString::new() });
                    }
                    Ok(SearchData::Cards(cards)) => {
                        let empty = cards.is_empty();
                        let (v, urls) = build_cards(&st, &cards, 320);
                        st.search_cards_urls = urls;
                        st.search_cards = cards;
                        st.search_cards_model.set_vec(v);
                        ui.set_search_cards_round(round);
                        ui.set_search_status(if empty { "Ничего не нашлось".into() } else { SharedString::new() });
                    }
                    Err(e) => {
                        let _ = crate::config::log(format!("Android: поиск: {e}"));
                        ui.set_search_status(format!("Поиск не удался: {e}").into());
                    }
                }
            }
            Event::Lyrics { gen, res } => {
                let mut st = state.borrow_mut();
                if st.lyrics_gen != gen {
                    continue;
                }
                st.lyrics_pending.clear();
                st.lyrics_busy = false;
                ui.set_lyrics_busy(false);
                match res {
                    Ok(data) => {
                        let cur = if data.plain { -1 } else { 0 };
                        ui.set_lyrics_lines(string_model(data.lines.clone()));
                        ui.set_lyrics_source(data.source.clone().into());
                        ui.set_lyrics_error(SharedString::new());
                        set_int(&mut st.cache.lyrics_current, cur, |v| ui.set_lyrics_current(v));
                        st.lyrics = Some(data);
                    }
                    Err(e) => {
                        ui.set_lyrics_error(e.into());
                        ui.set_lyrics_lines(string_model(Vec::<String>::new()));
                        ui.set_lyrics_source(SharedString::new());
                        set_int(&mut st.cache.lyrics_current, -1, |v| ui.set_lyrics_current(v));
                    }
                }
            }
            Event::UpdateChecked { gen, res } => {
                let mut st = state.borrow_mut();
                if st.update_gen != gen {
                    continue;
                }
                st.update_busy = false;
                match res {
                    Ok(None) => {
                        st.update_state = 2;
                        st.update_msg.clear();
                    }
                    Ok(Some(r)) => {
                        st.update_state = 3;
                        st.update_version = r.version.clone();
                        st.update_release = Some(r);
                        st.update_msg.clear();
                    }
                    Err(e) => {
                        st.update_state = 6;
                        st.update_msg = format!("Не удалось проверить: {e}");
                    }
                }
                ui.set_update_state(st.update_state);
                ui.set_update_version(st.update_version.clone().into());
                ui.set_update_message(st.update_msg.clone().into());
                ui.set_update_detail(SharedString::new());
            }
            Event::UpdateProgress { gen, done, total } => {
                let st = state.borrow();
                if st.update_gen != gen || !st.update_busy {
                    continue;
                }
                let frac = if total > 0 { (done as f32 / total as f32).clamp(0.0, 1.0) } else { 0.0 };
                let mb = |b: u64| format!("{:.1}", b as f64 / (1024.0 * 1024.0)).replace('.', ",");
                let detail = if total > 0 { format!("{} / {} МБ", mb(done), mb(total)) } else { format!("{} МБ", mb(done)) };
                ui.set_update_progress(frac);
                ui.set_update_detail(detail.into());
            }
            Event::UpdateReady { gen, res } => {
                let mut st = state.borrow_mut();
                if st.update_gen != gen {
                    continue;
                }
                st.update_busy = false;
                ui.set_update_detail(SharedString::new());
                match res {
                    Ok(path) => {
                        st.update_state = 5;
                        st.update_msg = "Открываем установщик…".into();
                        ui.set_update_progress(1.0);
                        if !crate::sys::install_apk(&path) {
                            st.update_state = 6;
                            st.update_msg = "Не удалось открыть установщик".into();
                        }
                    }
                    Err(e) => {
                        st.update_state = 6;
                        st.update_msg = format!("Не удалось скачать: {e}");
                    }
                }
                ui.set_update_state(st.update_state);
                ui.set_update_message(st.update_msg.clone().into());
            }
            Event::Cover { url, px, buf } => {
                let mut st = state.borrow_mut();
                st.pending_covers.borrow_mut().remove(&url);
                st.failed_covers.borrow_mut().remove(&url);
                let img = Image::from_rgba8(buf);
                st.covers.borrow_mut().insert(url.clone(), px, img.clone());
                if st.track_cover_url == url {
                    ui.set_cover(img.clone());
                }
                let sub_hit = st.sub.as_ref().map(|s| s.cover_url == url).unwrap_or(false);
                if sub_hit {
                    ui.set_sub_cover(img.clone());
                }
                if st.artist_cover_url == url {
                    ui.set_artist_cover(img.clone());
                }
                if st.coll_likes_cover_url == url {
                    ui.set_coll_likes_cover(img.clone());
                }
                patch_cover(&mut st, &url, &img);
            }
            Event::CoverFailed { url } => {
                let st = state.borrow();
                st.pending_covers.borrow_mut().remove(&url);
                let mut f = st.failed_covers.borrow_mut();
                f.retain(|_, at| at.elapsed() < Duration::from_secs(120));
                f.insert(url, Instant::now());
            }
            Event::BgColor { url, color, home } => {
                let st = state.borrow();
                if st.track_bg_url == url {
                    ui.set_player_bg(color);
                    ui.set_home_bg(home);
                }
            }
            Event::LikeDone { err } => {
                let mut st = state.borrow_mut();
                match &err {
                    Some(e) => {
                        let _ = crate::config::log(format!("Android: лайк: {e}"));
                        let msg = format!("Лайк не сохранён: {e}");
                        st.service_error = Some((msg.clone(), Instant::now()));
                        say(&mut st, msg);
                    }
                    None => {
                        let _ = crate::config::log("Android: лайк: ок".to_string());
                    }
                }
                sync_all_row_flags(&st);
            }
            Event::VkOpen { gen, url } => {
                let mut st = state.borrow_mut();
                if st.vk_gen != gen {
                    continue;
                }
                st.vk_url = url.clone();
                ui.set_vk_status("Откройте ВКонтакте и подтвердите вход…".into());
                crate::sys::open_url(&url);
            }
            Event::VkCodeRequired { gen } => {
                let st = state.borrow();
                if st.vk_gen != gen {
                    continue;
                }
                ui.set_vk_code_required(true);
                ui.set_vk_code(SharedString::new());
                ui.set_vk_error(SharedString::new());
                ui.set_vk_status("Введите 6-значный код из приложения ВКонтакте".into());
            }
            Event::VkCodeAccepted { gen } => {
                let st = state.borrow();
                if st.vk_gen != gen {
                    continue;
                }
                ui.set_vk_code_required(false);
                ui.set_vk_code(SharedString::new());
                ui.set_vk_error(SharedString::new());
                ui.set_vk_status("Код принят, подтверждаем вход…".into());
            }
            Event::VkError { gen, message } => {
                let st = state.borrow();
                if st.vk_gen != gen {
                    continue;
                }
                ui.set_vk_error(message.into());
            }
            Event::VkFailed { gen, message } => {
                let st = state.borrow();
                if st.vk_gen != gen {
                    continue;
                }
                ui.set_vk_busy(false);
                ui.set_vk_code_required(false);
                ui.set_vk_status(SharedString::new());
                ui.set_vk_error(message.into());
            }
            Event::VkDone { gen } => {
                let mut st = state.borrow_mut();
                if st.vk_gen != gen {
                    continue;
                }
                ui.set_vk_busy(false);
                ui.set_vk_code_required(false);
                ui.set_vk_code(SharedString::new());
                ui.set_vk_status(SharedString::new());
                ui.set_vk_error(SharedString::new());
                ui.set_vk_logged_in(true);
                st.cache.vk_logged_in = Some(true);
                if st.service == 3 {
                    reset_home(ui, &mut st);
                    reset_coll(ui, &mut st);
                    load_tab(ui, &mut st, tx);
                }
            }
            Event::ScLogin { gen, res } => {
                let mut st = state.borrow_mut();
                if st.sc_gen != gen {
                    continue;
                }
                ui.set_sc_busy(false);
                match res {
                    Ok(()) => {
                        ui.set_sc_logged_in(true);
                        st.cache.sc_logged_in = Some(true);
                        ui.set_sc_url(SharedString::new());
                        ui.set_sc_error(SharedString::new());
                        if st.service == 1 {
                            reset_home(ui, &mut st);
                            reset_coll(ui, &mut st);
                            load_tab(ui, &mut st, tx);
                        }
                    }
                    Err(e) => ui.set_sc_error(e.into()),
                }
            }
        }
    }
}

/// Контекстное меню трека (долгое нажатие на «…»): «Волна по треку», лайк, добавить в плейлист, исполнитель, альбом.
fn open_ctx_menu(ui: &AppWindow, st: &mut State, t: Track) {
    let yandex = is_yandex_id(&t.id);
    let liked = track_liked(st, &t.id);
    let can_add = yandex && st.cfg.token.is_some() && !st.uid.is_empty();
    let has_album = yandex && t.album_id.as_deref().map(|a| !a.trim().is_empty()).unwrap_or(false);
    ui.set_more_open(false);
    ui.set_artists_pick_open(false);
    ui.set_ctx_pl_open(false);
    ui.set_ctx_pl_busy(false);
    ui.set_ctx_playlists(string_model(Vec::<String>::new()));
    ui.set_ctx_title(title_of(&t).into());
    ui.set_ctx_sub(t.artists.clone().into());
    ui.set_ctx_liked(liked);
    ui.set_ctx_can_wave(yandex);
    ui.set_ctx_has_album(has_album);
    ui.set_ctx_can_add(can_add);
    ui.set_ctx_open(true);
    st.ctx_playlists.clear();
    st.ctx_track = Some(t);
}

fn close_ctx_menu(ui: &AppWindow, st: &mut State) {
    st.ctx_track = None;
    st.ctx_playlists.clear();
    ui.set_ctx_open(false);
    ui.set_ctx_pl_open(false);
    ui.set_ctx_pl_busy(false);
    ui.set_ctx_playlists(string_model(Vec::<String>::new()));
}

fn install_handlers(ui: &AppWindow, state: &Rc<RefCell<State>>, tx: &Sender<Event>) {
    let weak = ui.as_weak();

    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_login_open(move || {
            let Some(ui) = weak.upgrade() else { return };
            crate::sys::open_url(DEVICE_URL);
            let mut s = st.borrow_mut();
            if !ui.get_login_busy() && ui.get_login_code().is_empty() {
                login_start(&ui, &mut s, &tx);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_login_copy(move || {
            let Some(ui) = weak.upgrade() else { return };
            let code = ui.get_login_code().to_string();
            if code.is_empty() {
                return;
            }
            crate::sys::copy_text(&code);
            ui.set_login_copied(true);
            st.borrow_mut().login_copied_at = Some(Instant::now());
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_sheet_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            let open = !ui.get_sheet_open();
            st.borrow_mut().sheet_open = open;
            ui.set_sheet_open(open);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_sheet_close(move || {
            let Some(ui) = weak.upgrade() else { return };
            st.borrow_mut().sheet_open = false;
            ui.set_sheet_open(false);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_service_picked(move |svc: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.sheet_open = false;
            ui.set_sheet_open(false);
            switch_service(&ui, &mut s, &tx, svc);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_tab_clicked(move |tab: i32| {
            let Some(ui) = weak.upgrade() else { return };
            if !(0..=3).contains(&tab) {
                return;
            }
            let mut s = st.borrow_mut();
            // Смена вкладки закрывает все всплывшие страницы, чтобы они не перекрывали новую.
            s.return_player = false;
            s.return_artist = false;
            close_sub_ui(&ui, &mut s);
            close_artist_ui(&ui, &mut s);
            ui.set_more_open(false);
            ui.set_artists_pick_open(false);
            s.tab = tab;
            s.sheet_open = false;
            ui.set_sheet_open(false);
            ui.set_tab(tab);
            load_tab(&ui, &mut s, &tx);
        });
    }
    {
        let st = state.clone();
        ui.on_play_wave(move || {
            let s = st.borrow();
            if s.player.state().status == Status::Ready {
                s.player.send(Cmd::Wave(Source::Wave));
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_play_wheel(move |idx: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let Some(entry) = s.wheel.get(idx.max(0) as usize) else { return };
            let name = entry.name.clone();
            let action = entry.action.clone();
            match action {
                WheelAction::Settings => {
                    s.tab = 3;
                    ui.set_tab(3);
                }
                WheelAction::Album(id) => {
                    start_sub(&ui, &mut s, &tx, SubRequest::YaAlbum(id));
                }
                WheelAction::SharedWave => {
                    say(&mut s, "Общие волны пока недоступны на телефоне");
                }
                WheelAction::Play(seeds) => {
                    if s.player.state().status == Status::Ready {
                        let source = if seeds.len() == 1 && seeds[0] == crate::api::WAVE {
                            Source::Wave
                        } else {
                            Source::Wheel { seeds, title: name }
                        };
                        s.player.send(Cmd::Wave(source));
                    }
                }
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_wheel_changed(move |idx: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.wheel_center = idx;
            ui.set_wheel_center(idx);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_sc_wave_play(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.wave_gen += 1;
            let gen = s.wave_gen;
            let cur = s.player.state().track.map(|t| t.id).filter(|id| id.starts_with("sc:"));
            ui.set_status_text("Загружаем «Моя волна»…".into());
            let tx = tx.clone();
            std::thread::spawn(move || {
                let res = crate::sc::wave_tracks(cur);
                let _ = tx.send(Event::ScWave { gen, res });
            });
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_home_chip_clicked(move |idx: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(genre) = SC_CHIPS.get(idx.max(0) as usize).map(|s| s.to_string()) else { return };
            let mut s = st.borrow_mut();
            if s.service != 1 {
                return;
            }
            s.chip_gen += 1;
            let gen = s.chip_gen;
            let title = format!("Жанр: {genre}");
            s.home_title = title.clone();
            s.home_sub.clear();
            ui.set_home_title(title.into());
            ui.set_home_sub(SharedString::new());
            let tx = tx.clone();
            std::thread::spawn(move || {
                let res = crate::sc::search(&genre).map(|s| s.tracks);
                let _ = tx.send(Event::Chip { gen, title: genre, res });
            });
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_home_card_clicked(move |idx: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let target = s.home_cards.get(idx.max(0) as usize).map(|c| c.target.clone());
            if let Some(target) = target {
                open_card_target(&ui, &mut s, &tx, target);
            }
        });
    }
    {
        let st = state.clone();
        ui.on_home_row_clicked(move |idx: i32| {
            let s = st.borrow();
            let title = if s.home_title.is_empty() { service_title(s.service).to_string() } else { s.home_title.clone() };
            play_row(&s.player, &s.home_tracks, idx.max(0) as usize, ListKind::Tracks, "home", &title);
        });
    }
    {
        let st = state.clone();
        let tx = tx.clone();
        ui.on_home_row_like(move |idx: i32| {
            let track = st.borrow().home_tracks.get(idx.max(0) as usize).cloned();
            if let Some(track) = track {
                toggle_like_track(&st, &tx, track);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_home_row_artist(move |idx: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let track = st.borrow().home_tracks.get(idx.max(0) as usize).cloned();
            if let Some(track) = track {
                let mut s = st.borrow_mut();
                open_artist_by_track(&ui, &mut s, &tx, &track);
            }
        });
    }
    {
        let st = state.clone();
        ui.on_home_play(move || {
            let s = st.borrow();
            let title = if s.home_title.is_empty() { service_title(s.service).to_string() } else { s.home_title.clone() };
            play_all(&s.player, &s.home_tracks, ListKind::Tracks, "home", &title);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_coll_likes_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let svc = s.service;
            start_sub(&ui, &mut s, &tx, SubRequest::Likes(svc));
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_coll_artist_clicked(move |idx: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let target = s.coll_artists.get(idx.max(0) as usize).map(|c| c.target.clone());
            if let Some(target) = target {
                open_card_target(&ui, &mut s, &tx, target);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_coll_card_clicked(move |idx: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let target = s.coll_cards.get(idx.max(0) as usize).map(|c| c.target.clone());
            if let Some(target) = target {
                open_card_target(&ui, &mut s, &tx, target);
            }
        });
    }
    {
        // Старое имя: карточки коллекции.
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_card_clicked(move |idx: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let target = s.coll_cards.get(idx.max(0) as usize).map(|c| c.target.clone());
            if let Some(target) = target {
                open_card_target(&ui, &mut s, &tx, target);
            }
        });
    }
    {
        // Старые имена строк: главная текущего сервиса.
        let st = state.clone();
        ui.on_row_clicked(move |idx: i32| {
            let s = st.borrow();
            let title = if s.home_title.is_empty() { service_title(s.service).to_string() } else { s.home_title.clone() };
            play_row(&s.player, &s.home_tracks, idx.max(0) as usize, ListKind::Tracks, "home", &title);
        });
    }
    {
        let st = state.clone();
        let tx = tx.clone();
        ui.on_row_like(move |idx: i32| {
            let track = st.borrow().home_tracks.get(idx.max(0) as usize).cloned();
            if let Some(track) = track {
                toggle_like_track(&st, &tx, track);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_row_artist(move |idx: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let track = st.borrow().home_tracks.get(idx.max(0) as usize).cloned();
            if let Some(track) = track {
                let mut s = st.borrow_mut();
                open_artist_by_track(&ui, &mut s, &tx, &track);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_search_submitted(move |text: SharedString| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.search_last_query = text.trim().to_string();
            submit_search(&ui, &mut s, &tx);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_search_tab_clicked(move |i: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let max = search_tabs_for(s.service).len() as i32;
            if i < 0 || i >= max || i == s.search_tab {
                return;
            }
            s.search_tab = i;
            ui.set_search_tab(i);
            ui.set_search_cards_round(matches!((s.service, i), (0, 1) | (1, 2)));
            s.search_tracks.clear();
            s.search_cards.clear();
            s.search_rows_model.set_vec(Vec::<MRow>::new());
            s.search_cards_model.set_vec(Vec::<MCard>::new());
            s.search_rows_urls.clear();
            s.search_cards_urls.clear();
            if s.search_last_query.trim().is_empty() {
                ui.set_search_status(SharedString::new());
                ui.set_search_busy(false);
            } else {
                submit_search(&ui, &mut s, &tx);
            }
        });
    }
    {
        let st = state.clone();
        ui.on_search_row_clicked(move |idx: i32| {
            let s = st.borrow();
            play_row(&s.player, &s.search_tracks, idx.max(0) as usize, ListKind::Tracks, "search", "Поиск");
        });
    }
    {
        let st = state.clone();
        let tx = tx.clone();
        ui.on_search_row_like(move |idx: i32| {
            let track = st.borrow().search_tracks.get(idx.max(0) as usize).cloned();
            if let Some(track) = track {
                toggle_like_track(&st, &tx, track);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_search_row_artist(move |idx: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let track = st.borrow().search_tracks.get(idx.max(0) as usize).cloned();
            if let Some(track) = track {
                let mut s = st.borrow_mut();
                open_artist_by_track(&ui, &mut s, &tx, &track);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_search_card_clicked(move |idx: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let target = s.search_cards.get(idx.max(0) as usize).map(|c| c.target.clone());
            if let Some(target) = target {
                open_card_target(&ui, &mut s, &tx, target);
            }
        });
    }
    {
        let weak = weak.clone();
        ui.on_open_player(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_player_open(true);
            }
        });
    }
    {
        let weak = weak.clone();
        ui.on_close_player(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_player_open(false);
            ui.set_more_open(false);
        });
    }
    {
        let st = state.clone();
        ui.on_play_pause(move || {
            let s = st.borrow();
            if s.player.state().status == Status::Ready {
                s.player.send(Cmd::PlayPause);
            }
        });
    }
    {
        let st = state.clone();
        ui.on_next(move || {
            st.borrow().player.send(Cmd::Next);
        });
    }
    {
        let st = state.clone();
        ui.on_prev(move || {
            st.borrow().player.send(Cmd::Prev);
        });
    }
    {
        let st = state.clone();
        let tx = tx.clone();
        ui.on_like(move || {
            let track = st.borrow().player.state().track;
            if let Some(track) = track {
                toggle_like_track(&st, &tx, track);
            }
        });
    }
    {
        let st = state.clone();
        let tx = tx.clone();
        ui.on_dislike(move || {
            let mut s = st.borrow_mut();
            let cur = s.player.state().track;
            if let Some(t) = cur {
                if !is_yandex_id(&t.id) {
                    if crate::sc::is_liked(&t.id) {
                        set_like_async(&tx, t, false);
                    }
                    s.player.send(Cmd::Next);
                    return;
                }
            }
            s.player.send(Cmd::Dislike);
        });
    }
    {
        let st = state.clone();
        ui.on_seek(move |v: f32| {
            let s = st.borrow();
            let cur = s.player.state();
            let dur = if cur.duration > 0.0 {
                cur.duration
            } else {
                cur.track.as_ref().map(|t| t.duration_ms as f32 / 1000.0).unwrap_or(0.0)
            };
            if dur > 0.0 {
                s.player.send(Cmd::Seek(v.clamp(0.0, 1.0) * dur));
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_artist_all_tracks(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let Some(a) = s.artist.clone() else { return };
            s.return_artist = true;
            ui.set_artist_open(false);
            let cover = s.artist_cover_url.clone();
            let round = ui.get_artist_round();
            start_sub(&ui, &mut s, &tx, SubRequest::ArtistTracks { id: a.id, name: a.name, cover, round });
        });
    }
    {
        let st = state.clone();
        ui.on_lyric_line_clicked(move |idx: i32| {
            let s = st.borrow();
            let Some(l) = &s.lyrics else { return };
            if let Some((from, _)) = l.synced.get(idx.max(0) as usize) {
                s.player.send(Cmd::Seek(*from));
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_home_row_menu(move |i: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let t = s.home_tracks.get(i.max(0) as usize).cloned();
            if let Some(t) = t {
                open_ctx_menu(&ui, &mut s, t);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_search_row_menu(move |i: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let t = s.search_tracks.get(i.max(0) as usize).cloned();
            if let Some(t) = t {
                open_ctx_menu(&ui, &mut s, t);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_sub_row_menu(move |j: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let t = s.sub.as_ref().and_then(|sub| sub.tracks.get(j.max(0) as usize).cloned());
            if let Some(t) = t {
                open_ctx_menu(&ui, &mut s, t);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_artist_row_menu(move |j: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let t = s.artist.as_ref().and_then(|a| a.tracks.get(j.max(0) as usize).cloned());
            if let Some(t) = t {
                open_ctx_menu(&ui, &mut s, t);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_ctx_close(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            close_ctx_menu(&ui, &mut s);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_ctx_wave(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let t = s.ctx_track.clone();
            close_ctx_menu(&ui, &mut s);
            if let Some(t) = t {
                if is_yandex_id(&t.id) {
                    s.player.send(Cmd::TrackWave(t));
                }
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_ctx_like(move || {
            let Some(ui) = weak.upgrade() else { return };
            let t = {
                let mut s = st.borrow_mut();
                let t = s.ctx_track.clone();
                close_ctx_menu(&ui, &mut s);
                t
            };
            if let Some(t) = t {
                toggle_like_track(&st, &tx, t);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_ctx_add(move || {
            let Some(ui) = weak.upgrade() else { return };
            let (uid, token, has_track) = {
                let s = st.borrow();
                (s.uid.clone(), s.cfg.token.clone(), s.ctx_track.is_some())
            };
            if !has_track {
                return;
            }
            ui.set_ctx_pl_open(true);
            ui.set_ctx_pl_busy(true);
            ui.set_ctx_playlists(string_model(Vec::<String>::new()));
            let Some(token) = token.filter(|_| !uid.is_empty()) else {
                ui.set_ctx_pl_busy(false);
                return;
            };
            let tx = tx.clone();
            std::thread::spawn(move || {
                let res = Api::new(&token)
                    .playlists(&uid)
                    .map(|v| v.into_iter().map(|p| (p.title, p.kind)).collect::<Vec<_>>());
                let _ = tx.send(Event::CtxPlaylists { res });
            });
        });
    }
    {
        let weak = weak.clone();
        ui.on_ctx_add_close(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_ctx_pl_open(false);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_ctx_pl_pick(move |i: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let (kind, track, token, uid) = {
                let s = st.borrow();
                (
                    s.ctx_playlists.get(i.max(0) as usize).map(|x| x.1.clone()),
                    s.ctx_track.clone(),
                    s.cfg.token.clone(),
                    s.uid.clone(),
                )
            };
            let (Some(kind), Some(track), Some(token)) = (kind, track, token) else { return };
            if uid.is_empty() {
                return;
            }
            {
                let mut s = st.borrow_mut();
                close_ctx_menu(&ui, &mut s);
            }
            let tx = tx.clone();
            std::thread::spawn(move || {
                let res = Api::new(&token).add_to_playlist(&uid, &kind, &[track]);
                let _ = tx.send(Event::CtxAddDone { res });
            });
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_ctx_artist(move || {
            let Some(ui) = weak.upgrade() else { return };
            let t = {
                let mut s = st.borrow_mut();
                let t = s.ctx_track.clone();
                close_ctx_menu(&ui, &mut s);
                t
            };
            if let Some(t) = t {
                let mut s = st.borrow_mut();
                open_artist_by_track(&ui, &mut s, &tx, &t);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_ctx_album(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let t = s.ctx_track.clone();
            close_ctx_menu(&ui, &mut s);
            if let Some(t) = t {
                let aid = t.album_id.clone().filter(|a| !a.trim().is_empty() && is_yandex_id(&t.id));
                if let Some(aid) = aid {
                    s.sub_focus_track = Some(t.id.clone());
                    open_card_target(&ui, &mut s, &tx, CardTarget::YaAlbum(aid));
                }
            }
        });
    }
    {
        let st = state.clone();
        ui.on_toggle_repeat(move || {
            let s = st.borrow();
            let next = match s.player.state().repeat {
                Repeat::Off => Repeat::All,
                Repeat::All => Repeat::One,
                Repeat::One => Repeat::Off,
            };
            s.player.send(Cmd::Repeat(next));
        });
    }
    {
        let st = state.clone();
        ui.on_toggle_shuffle(move || {
            let s = st.borrow();
            let shuffle = s.player.state().shuffle;
            s.player.send(Cmd::Shuffle(!shuffle));
        });
    }
    {
        let st = state.clone();
        ui.on_track_wave(move || {
            let track = st.borrow().player.state().track;
            if let Some(track) = track {
                st.borrow().player.send(Cmd::TrackWave(track));
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_track_artist_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let track = s.player.state().track;
            if let Some(t) = track {
                // Плеер не скрываем: страница исполнителя открывается поверх него.
                ui.set_more_open(false);
                open_artist_by_track(&ui, &mut s, &tx, &t);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_track_title_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let track = s.player.state().track;
            let Some(t) = track else { return };
            let is_yandex = !(t.id.starts_with("sc:") || t.id.starts_with("yt:") || t.id.starts_with("vk:"));
            let album = t.album_id.clone().filter(|a| !a.trim().is_empty());
            match album {
                Some(aid) if is_yandex => {
                    s.sub_focus_track = Some(t.id.clone());
                    s.return_player = true;
                    ui.set_player_open(false);
                    ui.set_more_open(false);
                    open_card_target(&ui, &mut s, &tx, CardTarget::YaAlbum(aid));
                }
                _ => say(&mut s, "Альбом недоступен"),
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_artists_pick_close(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.artist_pick.clear();
            s.return_player = false;
            ui.set_artists_pick_open(false);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_artists_pick_chosen(move |idx: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let pick = s.artist_pick.get(idx.max(0) as usize).cloned();
            s.artist_pick.clear();
            ui.set_artists_pick_open(false);
            if let Some((svc, id, name)) = pick {
                open_artist(&ui, &mut s, &tx, svc, id, name);
            } else {
                s.return_player = false;
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_more_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            if let Some(t) = s.player.state().track {
                open_ctx_menu(&ui, &mut s, t);
            } else {
                ui.set_more_open(!ui.get_more_open());
            }
        });
    }
    {
        let weak = weak.clone();
        ui.on_more_close(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_more_open(false);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_lyrics_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            if s.lyrics_open {
                s.lyrics_open = false;
                s.lyrics_busy = false;
                s.lyrics_gen += 1;
                s.lyrics_pending.clear();
                ui.set_lyrics_open(false);
                ui.set_lyrics_busy(false);
                return;
            }
            s.lyrics_open = true;
            ui.set_lyrics_open(true);
            ui.set_more_open(false);
            ui.set_lyrics_error(SharedString::new());
            let track = s.player.state().track;
            let track_id = track.as_ref().map(|t| t.id.clone()).unwrap_or_default();
            if track_id.is_empty() {
                s.lyrics_busy = false;
                ui.set_lyrics_busy(false);
                ui.set_lyrics_lines(string_model(Vec::<String>::new()));
                ui.set_lyrics_source(SharedString::new());
                set_int(&mut s.cache.lyrics_current, -1, |v| ui.set_lyrics_current(v));
                return;
            }
            let cached = s.lyrics.as_ref().filter(|l| l.track_id == track_id).map(|l| {
                (l.lines.clone(), l.source.clone(), l.plain)
            });
            if let Some((lines, source, plain)) = cached {
                ui.set_lyrics_lines(string_model(lines));
                ui.set_lyrics_source(source.into());
                ui.set_lyrics_busy(false);
                s.lyrics_busy = false;
                let cur = if plain { -1 } else { 0 };
                set_int(&mut s.cache.lyrics_current, cur, |v| ui.set_lyrics_current(v));
            } else {
                lyrics_request(&ui, &mut s, &tx);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_lyrics_close(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.lyrics_open = false;
            s.lyrics_busy = false;
            s.lyrics_gen += 1;
            s.lyrics_pending.clear();
            ui.set_lyrics_open(false);
            ui.set_lyrics_busy(false);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_close_sub(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            close_sub_ui(&ui, &mut s);
            // Альбом открывали из плеера — возвращаемся в плеер (с открытым текстом).
            // «Популярные треки» открывали со страницы исполнителя — возвращаемся к ней.
            if s.return_artist && s.artist.is_some() {
                s.return_artist = false;
                ui.set_artist_open(true);
                if s.return_player {
                    s.return_player = false;
                    ui.set_player_open(true);
                }
            } else if s.return_player {
                s.return_player = false;
                ui.set_player_open(true);
            }
            s.return_artist = false;
        });
    }
    {
        let st = state.clone();
        ui.on_sub_play(move || {
            let s = st.borrow();
            let Some(sub) = &s.sub else { return };
            let cur = s.player.state().track.map(|t| t.id);
            if let Some(id) = cur.as_deref() {
                if let Some(pos) = sub.tracks.iter().position(|t| t.id == id) {
                    if s.player.state().playing {
                        s.player.send(Cmd::PlayPause);
                    } else {
                        play_list(&s.player, &sub.tracks, pos, ListKind::Tracks, "sub", &sub.title);
                    }
                    return;
                }
            }
            play_list(&s.player, &sub.tracks, 0, ListKind::Tracks, "sub", &sub.title);
        });
    }
    {
        let st = state.clone();
        ui.on_sub_wave(move || {
            let mut s = st.borrow_mut();
            if s.sub.as_ref().map(|x| x.can_wave).unwrap_or(false) {
                s.player.send(Cmd::Wave(Source::Wave));
                say(&mut s, "Волна запущена");
            }
        });
    }
    {
        let st = state.clone();
        ui.on_sub_row_clicked(move |j: i32| {
            let s = st.borrow();
            let Some(sub) = &s.sub else { return };
            play_row(&s.player, &sub.tracks, j.max(0) as usize, ListKind::Tracks, "sub", &sub.title);
        });
    }
    {
        let st = state.clone();
        let tx = tx.clone();
        ui.on_sub_row_like(move |j: i32| {
            let track = st.borrow().sub.as_ref().and_then(|sub| sub.tracks.get(j.max(0) as usize).cloned());
            if let Some(track) = track {
                toggle_like_track(&st, &tx, track);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_sub_row_artist(move |j: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let track = st.borrow().sub.as_ref().and_then(|sub| sub.tracks.get(j.max(0) as usize).cloned());
            if let Some(track) = track {
                let mut s = st.borrow_mut();
                open_artist_by_track(&ui, &mut s, &tx, &track);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_close_artist(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            close_artist_ui(&ui, &mut s);
        });
    }
    {
        let st = state.clone();
        ui.on_artist_play(move || {
            let s = st.borrow();
            let Some(a) = &s.artist else { return };
            play_all(&s.player, &a.tracks, ListKind::Artist, &a.id, &a.name);
        });
    }
    {
        let st = state.clone();
        ui.on_artist_wave(move || {
            let s = st.borrow();
            let Some(a) = &s.artist else { return };
            if !a.can_wave {
                return;
            }
            s.player.send(Cmd::Wave(Source::Wheel { seeds: vec![a.id.clone()], title: a.name.clone() }));
        });
    }
    {
        let st = state.clone();
        ui.on_artist_row_clicked(move |j: i32| {
            let s = st.borrow();
            let Some(a) = &s.artist else { return };
            play_row(&s.player, &a.tracks, j.max(0) as usize, ListKind::Artist, &a.id, &a.name);
        });
    }
    {
        let st = state.clone();
        let tx = tx.clone();
        ui.on_artist_row_like(move |j: i32| {
            let track = st.borrow().artist.as_ref().and_then(|a| a.tracks.get(j.max(0) as usize).cloned());
            if let Some(track) = track {
                toggle_like_track(&st, &tx, track);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_artist_row_artist(move |j: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let track = st.borrow().artist.as_ref().and_then(|a| a.tracks.get(j.max(0) as usize).cloned());
            if let Some(track) = track {
                let mut s = st.borrow_mut();
                open_artist_by_track(&ui, &mut s, &tx, &track);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_artist_card_clicked(move |j: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let target = s.artist.as_ref().and_then(|a| a.cards.get(j.max(0) as usize)).map(|c| c.target.clone());
            if let Some(target) = target {
                open_card_target(&ui, &mut s, &tx, target);
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_vk_login(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            vk_login_start(&ui, &mut s, &tx);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_vk_open(move || {
            let Some(ui) = weak.upgrade() else { return };
            let s = st.borrow();
            if !s.vk_url.is_empty() {
                crate::sys::open_url(&s.vk_url);
            } else {
                ui.set_vk_error("Ссылка ещё не готова — нажмите «Войти через ВКонтакте»".into());
            }
        });
    }
    {
        let weak = weak.clone();
        ui.on_vk_code_submit(move |code: SharedString| {
            let Some(ui) = weak.upgrade() else { return };
            let code: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
            if code.is_empty() {
                ui.set_vk_error("Введите код подтверждения".into());
                return;
            }
            if crate::vk::submit_code_current(&code) {
                ui.set_vk_code(SharedString::new());
                ui.set_vk_error(SharedString::new());
            } else {
                ui.set_vk_error("Вход уже не ожидается — нажмите «Войти через ВКонтакте» заново".into());
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_sc_login(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            ui.set_sc_error(SharedString::new());
            ui.set_sc_url(SharedString::new());
            match crate::sc::begin_login() {
                Ok(url) => {
                    s.sc_open_url = url.clone();
                    crate::sys::open_url(&url);
                }
                Err(e) => ui.set_sc_error(e.into()),
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_sc_open(move || {
            let Some(ui) = weak.upgrade() else { return };
            let s = st.borrow();
            if !s.sc_open_url.is_empty() {
                crate::sys::open_url(&s.sc_open_url);
            } else {
                ui.set_sc_error("Ссылка ещё не готова — нажмите «Открыть SoundCloud для входа»".into());
            }
        });
    }
    {
        let weak = weak.clone();
        ui.on_sc_paste(move || {
            let Some(ui) = weak.upgrade() else { return };
            let clip = crate::sys::read_clipboard();
            if clip.trim().is_empty() {
                ui.set_sc_error("Буфер обмена пуст — скопируйте адрес страницы из браузера".into());
            } else {
                ui.set_sc_error(SharedString::new());
                ui.set_sc_url(clip.into());
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_sc_url_submit(move |url: SharedString| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            sc_url_submit(&ui, &mut s, &tx, url.as_str());
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_toggle_anticensor(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.cfg.anticensor = !s.cfg.anticensor;
            crate::anticensor::set_enabled(s.cfg.anticensor);
            s.player.send(Cmd::Anticensor(s.cfg.anticensor));
            s.cfg.save();
            push_settings(&ui, &s.cfg);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_toggle_explicit(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.cfg.allow_explicit = !s.cfg.allow_explicit;
            crate::api::ALLOW_EXPLICIT.store(s.cfg.allow_explicit, Ordering::Relaxed);
            s.player.send(Cmd::AllowExplicit(s.cfg.allow_explicit));
            s.cfg.save();
            push_settings(&ui, &s.cfg);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_toggle_crossfade(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.cfg.crossfade = !s.cfg.crossfade;
            s.cfg.save();
            s.player.send(Cmd::Crossfade(if s.cfg.crossfade { s.cfg.crossfade_seconds.clamp(1, 24) } else { 0 }));
            push_settings(&ui, &s.cfg);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_set_crossfade(move |sec: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.cfg.crossfade_seconds = sec.clamp(1, 24) as u8;
            s.cfg.save();
            s.player.send(Cmd::Crossfade(if s.cfg.crossfade { s.cfg.crossfade_seconds } else { 0 }));
            push_settings(&ui, &s.cfg);
        });
    }
    {
        let weak = weak.clone();
        ui.on_whats_new_close(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_whats_new_open(false);
            crate::update::clear_whats_new();
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_toggle_service(move |idx: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            match idx {
                0 => s.cfg.service_yandex = !s.cfg.service_yandex,
                1 => s.cfg.service_soundcloud = !s.cfg.service_soundcloud,
                2 => s.cfg.service_youtube = !s.cfg.service_youtube,
                3 => s.cfg.service_vk = !s.cfg.service_vk,
                _ => return,
            }
            s.cfg.save();
            push_settings(&ui, &s.cfg);
            if !service_enabled(&s.cfg, s.service) {
                if let Some(next) = [0, 1, 2, 3].into_iter().find(|i| service_enabled(&s.cfg, *i)) {
                    switch_service(&ui, &mut s, &tx, next);
                } else {
                    s.return_player = false;
                    close_sub_ui(&ui, &mut s);
                    close_artist_ui(&ui, &mut s);
                    close_lyrics_ui(&ui, &mut s);
                    reset_home(&ui, &mut s);
                    reset_coll(&ui, &mut s);
                    clear_search(&ui, &mut s);
                    s.tab = 0;
                    ui.set_tab(0);
                }
            }
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_logout(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let svc = s.service;
            s.return_player = false;
            ui.set_artists_pick_open(false);
            close_sub_ui(&ui, &mut s);
            close_artist_ui(&ui, &mut s);
            close_lyrics_ui(&ui, &mut s);
            ui.set_more_open(false);
            ui.set_player_open(false);
            reset_home(&ui, &mut s);
            reset_coll(&ui, &mut s);
            clear_search(&ui, &mut s);
            ui.set_page_error(SharedString::new());
            if svc == 3 {
                crate::vk::cancel_login();
                s.vk_gen += 1;
                s.vk_url.clear();
                crate::vk::logout();
                ui.set_vk_logged_in(false);
                s.cache.vk_logged_in = Some(false);
                ui.set_vk_busy(false);
                ui.set_vk_code_required(false);
                ui.set_vk_code(SharedString::new());
                ui.set_vk_status(SharedString::new());
                ui.set_vk_error(SharedString::new());
            } else if svc == 1 {
                crate::sc::logout();
                ui.set_sc_logged_in(false);
                s.cache.sc_logged_in = Some(false);
                ui.set_sc_busy(false);
                ui.set_sc_url(SharedString::new());
                ui.set_sc_error(SharedString::new());
            } else if svc == 2 {
                crate::yt::logout();
                ui.set_yt_logged_in(false);
                s.cache.yt_logged_in = Some(false);
            } else {
                let token = s.cfg.token.clone();
                s.cfg.forget_login();
                s.uid.clear();
                s.cur_track_id.clear();
                s.track_cover_url.clear();
                s.track_bg_url.clear();
                s.player.send(Cmd::Logout);
                ui.set_has_track(false);
                ui.set_logged_in(false);
                s.cache.logged_in = Some(false);
                ui.set_login_busy(false);
                ui.set_login_code(SharedString::new());
                ui.set_login_error(SharedString::new());
                ui.set_login_copied(false);
                s.login_copied_at = None;
                s.wheel.clear();
                s.wheel_center = 0;
                s.wheel_loading = false;
                s.wheel_urls.clear();
                s.wheel_model.set_vec(Vec::<MWheel>::new());
                ui.set_wheel_center(0);
                ui.set_status_text(SharedString::new());
                if let Some(token) = token {
                    let tx = tx.clone();
                    std::thread::spawn(move || {
                        if let Err(e) = crate::auth::revoke(&token) {
                            let _ = crate::config::log(format!("Android: выход, токен не отозван: {e}"));
                        }
                        let _ = tx.send(Event::Revoked);
                    });
                }
                login_start(&ui, &mut s, &tx);
            }
            s.tab = 0;
            ui.set_tab(0);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_check_updates_now(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            if s.update_state == 1 || s.update_busy {
                return;
            }
            update_check_start(&ui, &mut s, &tx);
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        let tx = tx.clone();
        ui.on_update_install(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            if s.update_busy || s.update_state != 3 {
                return;
            }
            let Some(r) = s.update_release.clone() else { return };
            if r.apk.is_none() {
                s.update_state = 6;
                s.update_msg = "В релизе нет APK для Android".into();
                ui.set_update_state(6);
                ui.set_update_message(s.update_msg.clone().into());
                return;
            }
            s.update_busy = true;
            s.update_state = 4;
            s.update_msg.clear();
            // Запомним «Что нового»: покажем при первом запуске уже обновлённой версии.
            crate::update::save_whats_new(&r.version, &r.notes);
            ui.set_update_state(4);
            ui.set_update_message(SharedString::new());
            ui.set_update_detail(SharedString::new());
            ui.set_update_progress(0.0);
            let gen = s.update_gen;
            let tx = tx.clone();
            std::thread::spawn(move || {
                let dest = crate::sys::cache_base().join("updates").join("music-rust-update.apk");
                let txp = tx.clone();
                let mut last_pct: i64 = -1;
                let res = crate::update::download_apk_with_progress(&r, &dest, |done, total| {
                    let pct = if total > 0 { done as i64 * 100 / total as i64 } else { 0 };
                    if pct != last_pct {
                        last_pct = pct;
                        let _ = txp.send(Event::UpdateProgress { gen, done, total });
                    }
                })
                .map(|p| p.to_string_lossy().into_owned());
                let _ = tx.send(Event::UpdateReady { gen, res });
            });
        });
    }
    {
        let weak = weak.clone();
        let st = state.clone();
        ui.on_toggle_check_updates(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.cfg.check_updates = !s.cfg.check_updates;
            s.cfg.save();
            ui.set_check_updates(s.cfg.check_updates);
        });
    }
}

pub(crate) fn android_main(app: slint::android::AndroidApp) {
    crate::sys::init(&app);
    if slint::android::init(app).is_err() {
        let _ = crate::config::log("Android: slint::android::init не удался".to_string());
        return;
    }
    let mut cfg = Config::load_settings();
    if !cfg.service_yandex && !cfg.service_soundcloud && !cfg.service_youtube && !cfg.service_vk {
        cfg.service_yandex = true;
        cfg.service_soundcloud = true;
        cfg.service_youtube = true;
        cfg.service_vk = true;
        let _ = cfg.save();
    }
    crate::api::set_lang(&cfg.lang);
    crate::api::ALLOW_EXPLICIT.store(cfg.allow_explicit, Ordering::Relaxed);
    crate::anticensor::set_enabled(cfg.anticensor);
    crate::crossfade::models::set_enabled(cfg.crossfade && cfg.advanced_automix);
    let _ = crate::config::log(format!("Android запуск: {} {}", env!("APP_NAME"), env!("CARGO_PKG_VERSION")));

    let ui = match AppWindow::new() {
        Ok(ui) => ui,
        Err(e) => {
            let _ = crate::config::log(format!("Android: окно не создано: {e}"));
            return;
        }
    };
    ui.set_top(crate::sys::status_bar_height());
    push_settings(&ui, &cfg);
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    ui.set_check_updates(cfg.check_updates);
    ui.set_update_state(0);
    ui.set_update_progress(0.0);
    // «Что нового» после обновления из приложения.
    if let Some(notes) = crate::update::read_whats_new() {
        ui.set_whats_new_text(notes.into());
        ui.set_whats_new_open(true);
    }
    ui.set_vk_logged_in(crate::vk::is_logged_in());
    ui.set_sc_logged_in(crate::sc::is_logged_in());
    ui.set_yt_logged_in(crate::yt::logged_in());
    ui.set_service(0);
    ui.set_tab(0);
    ui.set_sheet_open(false);
    ui.set_search_tabs(string_model(search_tabs_for(0).iter().map(|s| s.to_string())));
    ui.set_search_tab(0);
    ui.set_search_cards_round(false);
    ui.set_lyrics_open(false);
    ui.set_more_open(false);
    ui.set_artist_open(false);
    ui.set_sub_can_wave(false);
    ui.set_coll_artists_open(false);
    ui.set_sc_wave_title("Моя волна".into());

    let wheel_model: Rc<VecModel<MWheel>> = Rc::new(VecModel::from(Vec::<MWheel>::new()));
    ui.set_wheel(wheel_model.clone().into());
    let home_model: Rc<VecModel<MRow>> = Rc::new(VecModel::from(Vec::<MRow>::new()));
    ui.set_home_rows(home_model.clone().into());
    let home_cards_model: Rc<VecModel<MCard>> = Rc::new(VecModel::from(Vec::<MCard>::new()));
    ui.set_home_cards(home_cards_model.clone().into());
    let coll_artists_model: Rc<VecModel<MCard>> = Rc::new(VecModel::from(Vec::<MCard>::new()));
    ui.set_coll_artists(coll_artists_model.clone().into());
    let coll_cards_model: Rc<VecModel<MCard>> = Rc::new(VecModel::from(Vec::<MCard>::new()));
    ui.set_coll_cards(coll_cards_model.clone().into());
    let sub_rows_model: Rc<VecModel<MRow>> = Rc::new(VecModel::from(Vec::<MRow>::new()));
    ui.set_sub_rows(sub_rows_model.clone().into());
    let artist_model: Rc<VecModel<MRow>> = Rc::new(VecModel::from(Vec::<MRow>::new()));
    ui.set_artist_rows(artist_model.clone().into());
    let artist_cards_model: Rc<VecModel<MCard>> = Rc::new(VecModel::from(Vec::<MCard>::new()));
    ui.set_artist_cards(artist_cards_model.clone().into());
    let search_rows_model: Rc<VecModel<MRow>> = Rc::new(VecModel::from(Vec::<MRow>::new()));
    ui.set_search_rows(search_rows_model.clone().into());
    let search_cards_model: Rc<VecModel<MCard>> = Rc::new(VecModel::from(Vec::<MCard>::new()));
    ui.set_search_cards(search_cards_model.clone().into());

    let player = Player::spawn(Arc::new(crate::media_android::changed));
    crate::media_android::start(player.clone());
    player.send(Cmd::Volume(cfg.volume));
    player.send(Cmd::Rules(cfg.playback_rules.clone()));
    player.send(Cmd::Anticensor(cfg.anticensor));
    player.send(Cmd::AllowExplicit(cfg.allow_explicit));
    player.send(Cmd::Crossfade(if cfg.crossfade { cfg.crossfade_seconds.clamp(1, 24) } else { 0 }));

    let (tx, rx) = std::sync::mpsc::channel::<Event>();
    // Пул потоков загрузки обложек: без него на экран со списком создаются десятки потоков разом.
    let (cover_tx, cover_rx) = std::sync::mpsc::channel::<(String, u32)>();
    let cover_rx = Arc::new(std::sync::Mutex::new(cover_rx));
    for _ in 0..4 {
        let rx = cover_rx.clone();
        let tx = tx.clone();
        std::thread::spawn(move || loop {
            let job = {
                let guard = rx.lock().unwrap();
                guard.recv()
            };
            let Ok((url, px)) = job else { return };
            let Some(bytes) = crate::images::cover_bytes(&url, px) else {
                let _ = tx.send(Event::CoverFailed { url });
                continue;
            };
            let Some(buf) = decode_cover(&bytes, px) else {
                let _ = tx.send(Event::CoverFailed { url });
                continue;
            };
            let _ = tx.send(Event::Cover { url, px, buf });
        });
    }
    // Один поток на доминирующий цвет фона плеера вместо потока на каждый трек.
    let bg_slot: BgSlot = Arc::new((Mutex::new(None), Condvar::new()));
    {
        let slot = bg_slot.clone();
        let tx = tx.clone();
        std::thread::spawn(move || loop {
            let url = {
                let (lock, cv) = &*slot;
                let mut guard = lock.lock().unwrap();
                while guard.is_none() {
                    guard = cv.wait(guard).unwrap();
                }
                guard.take().unwrap()
            };
            let Some(bytes) = crate::images::cover_bytes(&url, 48) else { continue };
            let Ok(img) = image::load_from_memory(&bytes) else { continue };
            let rgb = img.to_rgb8();
            let n = (rgb.width() as u64) * (rgb.height() as u64);
            if n == 0 {
                continue;
            }
            // Доминирующий насыщенный цвет обложки: взвешиваем пиксели по насыщенности.
            let (mut wr, mut wg, mut wb, mut w) = (0f64, 0f64, 0f64, 0f64);
            for p in rgb.pixels() {
                let mx = p[0].max(p[1]).max(p[2]) as f64;
                let mn = p[0].min(p[1]).min(p[2]) as f64;
                let sat = mx - mn;
                let wgt = sat * sat + 1.0;
                wr += p[0] as f64 * wgt;
                wg += p[1] as f64 * wgt;
                wb += p[2] as f64 * wgt;
                w += wgt;
            }
            let (dr, dg, db) = ((wr / w) as f32 / 255.0, (wg / w) as f32 / 255.0, (wb / w) as f32 / 255.0);
            let mx = dr.max(dg).max(db);
            let mn = dr.min(dg).min(db);
            let delta = mx - mn;
            let mut h = if delta > 0.0 {
                if mx == dr {
                    ((dg - db) / delta).rem_euclid(6.0)
                } else if mx == dg {
                    (db - dr) / delta + 2.0
                } else {
                    (dr - dg) / delta + 4.0
                }
            } else {
                0.0
            } / 6.0;
            let mut s = if mx > 0.0 { delta / mx } else { 0.0 };
            if s < 0.06 {
                // Почти чёрно-белая обложка: спокойный нейтральный оттенок вместо грязно-серого.
                h = 0.62;
                s = 0.14;
            }
            let hsv = |h: f32, s: f32, v: f32| -> slint::Color {
                let c = v * s;
                let x = c * (1.0 - ((h * 6.0).rem_euclid(2.0) - 1.0).abs());
                let m = v - c;
                let (r1, g1, b1) = match (h * 6.0).floor() as i32 {
                    0 => (c, x, 0.0),
                    1 => (x, c, 0.0),
                    2 => (0.0, c, x),
                    3 => (0.0, x, c),
                    4 => (x, 0.0, c),
                    _ => (c, 0.0, x),
                };
                let to = |f: f32| ((f + m).clamp(0.0, 1.0) * 255.0) as u8;
                slint::Color::from_rgb_u8(to(r1), to(g1), to(b1))
            };
            // Плеер — тёмный насыщенный тон; фон главной — спокойный приглушённый (он идёт
            // мягким градиентом только в верхней части экрана, база — #101014), оба под белый текст.
            let color = hsv(h, s.clamp(0.30, 0.85), 0.23);
            let home = hsv(h, s.clamp(0.30, 0.70), 0.27);
            let _ = tx.send(Event::BgColor { url, color, home });
        });
    }
    let state = Rc::new(RefCell::new(State {
        cfg,
        player,
        uid: String::new(),
        service: 0,
        tab: 0,
        sheet_open: false,
        covers: RefCell::new(CoverCache::new()),
        pending_covers: RefCell::new(HashSet::new()),
        failed_covers: RefCell::new(HashMap::new()),
        cover_tx,
        wheel: Vec::new(),
        wheel_model,
        wheel_urls: Vec::new(),
        wheel_center: 0,
        wheel_loading: false,
        home_tracks: Vec::new(),
        home_model,
        home_urls: Vec::new(),
        home_cards: Vec::new(),
        home_cards_model,
        home_cards_urls: Vec::new(),
        home_title: String::new(),
        home_sub: String::new(),
        home_loaded: false,
        home_loading: false,
        home_service: -1,
        home_gen: 0,
        coll_artists: Vec::new(),
        coll_artists_model,
        coll_artists_urls: Vec::new(),
        coll_cards: Vec::new(),
        coll_cards_model,
        coll_cards_urls: Vec::new(),
        coll_artists_open: false,
        coll_cards_title: String::new(),
        coll_likes_cover_url: String::new(),
        coll_loaded: false,
        coll_busy: false,
        coll_service: -1,
        coll_gen: 0,
        sub: None,
        sub_rows_model,
        sub_urls: Vec::new(),
        sub_gen: 0,
        sub_focus_track: None,
        sub_win_start: 0,
        sub_count: 0,
        return_player: false,
        return_artist: false,
        search_tab: 0,
        search_last_query: String::new(),
        search_tracks: Vec::new(),
        search_rows_model,
        search_rows_urls: Vec::new(),
        search_cards: Vec::new(),
        search_cards_model,
        search_cards_urls: Vec::new(),
        search_gen: Arc::new(AtomicU64::new(0)),
        artist: None,
        artist_model,
        artist_urls: Vec::new(),
        artist_cards_model,
        artist_cards_urls: Vec::new(),
        artist_cover_url: String::new(),
        artist_gen: 0,
        artist_pick: Vec::new(),
        ctx_track: None,
        ctx_playlists: Vec::new(),
        lyrics_open: false,
        lyrics_busy: false,
        lyrics: None,
        lyrics_pending: String::new(),
        lyrics_gen: 0,
        update_state: 0,
        update_version: String::new(),
        update_msg: String::new(),
        update_release: None,
        update_busy: false,
        update_gen: 0,
        cache: Cache::default(),
        bg_slot,
        login_gen: 0,
        wave_gen: 0,
        chip_gen: 0,
        likes_rev: 0,
        vk_gen: 0,
        vk_url: String::new(),
        sc_gen: 0,
        sc_open_url: String::new(),
        service_error: None,
        toast: None,
        track_cover_url: String::new(),
        track_bg_url: String::new(),
        cur_track_id: String::new(),
        diag_next: None,
        diag_cpu: None,
        diag_mem_text: String::new(),
        login_copied_at: None,
    }));

    install_handlers(&ui, &state, &tx);
    {
        let mut st = state.borrow_mut();
        restore_login(&ui, &mut st, &tx);
        if !st.cfg.has_saved_login() {
            login_start(&ui, &mut st, &tx);
        }
        if st.cfg.check_updates && crate::update::AVAILABLE {
            update_check_start(&ui, &mut st, &tx);
        }
    }

    // Диагностика: PSS/RSS процесса из /proc/self и загрузка CPU по utime+stime (USER_HZ=100).
    fn proc_memory_kb() -> (u64, u64) {
        let (mut pss, mut rss) = (0u64, 0u64);
        if let Ok(s) = std::fs::read_to_string("/proc/self/smaps_rollup") {
            for line in s.lines() {
                if let Some(v) = line.strip_prefix("Pss:") {
                    pss = v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
                } else if let Some(v) = line.strip_prefix("Rss:") {
                    rss = v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
                }
            }
        }
        if rss == 0 {
            if let Some(r) = std::fs::read_to_string("/proc/self/statm")
                .ok()
                .and_then(|s| s.split_whitespace().nth(1).and_then(|x| x.parse::<u64>().ok()))
            {
                rss = r * 4;
                if pss == 0 {
                    pss = rss;
                }
            }
        }
        (pss, rss)
    }
    fn proc_cpu_ticks() -> Option<u64> {
        let s = std::fs::read_to_string("/proc/self/stat").ok()?;
        let f: Vec<&str> = s.rsplit_once(')')?.1.split_whitespace().collect();
        let utime: u64 = f.get(11)?.parse().ok()?;
        let stime: u64 = f.get(12)?.parse().ok()?;
        Some(utime + stime)
    }
    fn update_resources(ui: &AppWindow, st: &Rc<RefCell<State>>) {
        let mut s = st.borrow_mut();
        if s.tab != 3 {
            s.diag_next = None;
            return;
        }
        let now = Instant::now();
        if s.diag_next.is_some_and(|t| now < t) {
            return;
        }
        s.diag_next = Some(now + Duration::from_secs(2));
        let (pss, rss) = proc_memory_kb();
        let mem = format!("{:.0} МБ (PSS) · {:.0} МБ (RSS)", pss as f64 / 1024.0, rss as f64 / 1024.0);
        if mem != s.diag_mem_text {
            ui.set_res_mem(mem.clone().into());
            s.diag_mem_text = mem;
        }
        let ticks = proc_cpu_ticks();
        let cpu = match (s.diag_cpu, ticks) {
            (Some((pt, pat)), Some(t)) => {
                let dt = now.duration_since(pat).as_secs_f64();
                if dt > 0.0 {
                    Some((t.saturating_sub(pt)) as f64 / 100.0 / dt * 100.0)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(t) = ticks {
            s.diag_cpu = Some((t, now));
        }
        let cpu_text = match cpu {
            Some(c) => format!("{c:.1}% процесса"),
            None => "измеряем…".to_string(),
        };
        ui.set_res_cpu(cpu_text.into());
    }

    let timer = Timer::default();
    {
        let weak = ui.as_weak();
        let st = state.clone();
        let rx = Rc::new(rx);
        let tx2 = tx.clone();
        // Периодическая автопроверка обновлений на Android: как на десктопе, раз в POLL (30 мин).
        let mut last_auto = Instant::now();
        timer.start(TimerMode::Repeated, Duration::from_millis(200), move || {
            let Some(ui) = weak.upgrade() else { return };
            process_events(&ui, &st, &rx, &tx2);
            sync_player(&ui, &st, &tx2);
            update_sub_window(&ui, &st);
            if last_auto.elapsed() >= crate::update::POLL {
                last_auto = Instant::now();
                let mut s = st.borrow_mut();
                if s.cfg.check_updates
                    && crate::update::AVAILABLE
                    && !s.update_busy
                    && s.update_state != 1
                    && s.update_state != 3
                    && s.update_state != 4
                    && s.update_state != 5
                {
                    update_check_start(&ui, &mut s, &tx2);
                }
            }
            update_resources(&ui, &st);
        });
    }

    let _ = ui.run();
    drop(timer);
}
