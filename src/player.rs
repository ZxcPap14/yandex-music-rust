//! Аудио-движок: очередь, загрузка и предзагрузка треков, фидбек волне, воспроизведение.
//! Живёт в своём потоке, UI шлёт ему команды и читает `Shared`.

use crate::api::{personal_wave_seeds, Account, Api, Batch, Res, Track, WaveSession, WAVE};
use crate::config::log;
use crate::eq::{Eq, EqParams};
use crate::stream::Buf;
use crate::audio_decoder::Decoder;
use rodio::{OutputStream, Sink, Source as _};
use std::collections::{HashSet, VecDeque};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Короткий фейд при смене/остановке трека, мс (не путать с кроссфейдом).
const FADE_MS: i32 = 180;

#[derive(Clone, PartialEq, Default, Debug)]
pub enum Status {
    #[default]
    LoggedOut,
    Ready,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ListKind {
    Playlist,
    Album,
    Artist,
    Likes,
    Tracks,
}

/// Что сейчас играет.
#[derive(Clone, PartialEq, Debug, Default)]
pub enum Source {
    #[default]
    Wave,
    /// Волна по станции: `artist:ID`, `track:ID`, `album:ID`, `playlist:UID_KIND`.
    Seed { station: String, header: String, title: String },
    Wheel { seeds: Vec<String>, title: String },
    SharedWave { id: String, seeds: Vec<String>, title: String },
    List { kind: ListKind, id: String, title: String },
}

impl Source {
    pub fn station(&self) -> Option<&str> {
        match self {
            Source::Wave => Some(WAVE),
            Source::Seed { station, .. } => Some(station),
            Source::Wheel { seeds, .. } | Source::SharedWave { seeds, .. } => seeds.first().map(String::as_str),
            Source::List { .. } => None,
        }
    }

    pub fn explicit_seeds(&self) -> Option<&[String]> {
        match self {
            Source::Wheel { seeds, .. } | Source::SharedWave { seeds, .. } => Some(seeds),
            _ => None,
        }
    }

    pub fn private_wave(&self) -> bool {
        matches!(self, Source::SharedWave { .. })
    }

    pub fn personal_wave(&self) -> bool {
        match self {
            Source::Wave => true,
            Source::Wheel { seeds, .. } => personal_wave_seeds(seeds),
            _ => false,
        }
    }
}

/// Что играть, когда список закончится.
#[derive(Clone, Debug)]
pub enum After {
    Loop,
    Wave(Source),
}

#[derive(Clone, Copy, PartialEq, Default, Debug)]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

#[derive(Clone, Default)]
pub struct Shared {
    pub status: Status,
    pub uid: String,
    pub login: String,
    pub has_plus: bool,
    pub track: Option<Track>,
    audio: std::sync::Weak<Buf>,
    pub source: Source,
    pub upcoming: Arc<[Track]>,
    pub likes_revision: u64,
    pub library_revision: u64,
    like_notice: Option<(Arc<Track>, bool)>,
    pub playing: bool,
    pub loading: bool,
    pub position: f32,
    pub duration: f32,
    pub volume: f32,
    pub repeat: Repeat,
    pub shuffle: bool,
    pub mix_transition: String,
    pub error: Option<(String, Instant)>,
}

pub enum Cmd {
    Login { token: String, account: Account },
    Logout,
    PlayPause,
    /// Снять с паузы (если уже играет — ничего не делать).
    Resume,
    Next,
    Prev,
    Seek(f32),
    Volume(f32),
    LikeTrack(Track),
    Dislike,
    Wave(Source),
    TrackWave(Track),
    SetWaveFilters { source: Source, finish: WaveFilterResult },
    WaveRoomLeft(String),
    PlayList { source: Source, tracks: Arc<[Track]>, start: usize, selected: bool, after: After },
    /// Перейти к треку из очереди (индекс в `upcoming`).
    Jump(usize),
    Repeat(Repeat),
    Crossfade(u8),
    AdvancedAutomix,
    Shuffle(bool),
    /// «Играть следующим» (`next`) или «Добавить в конец очереди».
    Enqueue { track: Track, next: bool },
    /// Переключатель «Треки 18+».
    AllowExplicit(bool),
    Anticensor(bool),
    CatalogUpdated,
    Rules(crate::playback_rules::PlaybackRules),
}

enum Msg {
    Cmd(Cmd),
    Likes(u64, Res<Vec<String>>),
    LikeSaved { session: u64, track: Track, liked: bool, result: Res<()> },
    Batch { res: Res<Batch>, feedbacks: Vec<serde_json::Value>, replace: bool, gen: u64 },
    WaveFilters { source: Source, res: Res<Batch>, gen: u64, finish: WaveFilterResult },
    Audio { gen: u64, res: Res<Audio>, cue: f32, resume: Option<f32> },
    Prefetch { id: String, revision: u64, res: Res<Audio> },
    Output(Option<String>),
    Error(String),
}

type Notify = Arc<dyn Fn() + Send + Sync>;
type WaveFilterResult = Box<dyn FnOnce(Res<()>) + Send>;
type Job = Box<dyn FnOnce() + Send>;
pub type Likes = Arc<Mutex<HashSet<String>>>;

#[derive(Clone)]
pub struct Player {
    tx: Sender<Msg>,
    shared: Arc<Mutex<Shared>>,
    likes: Likes,
    pub eq: Arc<EqParams>,
    selection: Arc<std::sync::atomic::AtomicU64>,
}

impl Player {
    pub fn spawn(notify: Notify) -> Player {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Mutex::new(Shared { volume: 0.6, ..Default::default() }));
        let likes: Likes = Default::default();
        let eq: Arc<EqParams> = Default::default();
        let p = Player { tx: tx.clone(), shared: shared.clone(), likes: likes.clone(), eq: eq.clone(), selection: Default::default() };
        thread::Builder::new()
            .name("audio".into())
            .spawn(move || Engine::new(tx, shared, likes, notify, eq).run(rx))
            .expect("audio thread");
        p
    }

    pub fn select(&self) -> u64 {
        self.selection.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
    }

    pub fn selected(&self, id: u64) -> bool {
        self.selection.load(std::sync::atomic::Ordering::SeqCst) == id
    }

    pub fn send(&self, c: Cmd) {
        if matches!(c, Cmd::PlayList { .. } | Cmd::TrackWave(_) | Cmd::Wave(_) | Cmd::Prev | Cmd::Next
            | Cmd::Jump(_) | Cmd::Login { .. } | Cmd::Logout | Cmd::PlayPause | Cmd::Dislike | Cmd::SetWaveFilters { .. }) {
            self.select();
        }
        let _ = self.tx.send(Msg::Cmd(c));
    }

    pub fn state(&self) -> Shared {
        self.shared.lock().unwrap().clone()
    }

    pub fn current_audio(&self) -> Option<(String, Arc<Buf>)> {
        let state = self.shared.lock().unwrap();
        if state.loading { return None; }
        Some((state.track.as_ref()?.id.clone(), state.audio.upgrade()?))
    }

    pub fn position(&self) -> f32 {
        self.shared.lock().unwrap().position
    }

    pub fn take_like_notice(&self) -> Option<(Arc<Track>, bool)> {
        self.shared.lock().unwrap().like_notice.take()
    }

    pub fn take_error(&self) -> Option<String> {
        self.shared.lock().unwrap().error.take().map(|(message, _)| message)
    }

    pub fn liked_ids(&self) -> HashSet<String> {
        self.likes.lock().unwrap().clone()
    }

    pub fn is_liked(&self, id: &str) -> bool {
        self.likes.lock().unwrap().contains(id)
    }

}

/// Сколько живёт сессия волны без прослушивания: оригинал начинает новую через 9 часов.
const WAVE_SESSION_TTL: u64 = 9 * 3600;

/// `from` «Моей волны» у оригинала, когда её запускают с главной.
const WAVE_FROM: &str = "desktop-wave_landing_screen-my_wave-radio-default";

struct WaveState {
    uid: String,
    session: String,
    /// Последний трек волны: с ним сессия клонируется после перезапуска.
    last: String,
    at: u64,
    seeds: Option<Vec<String>>,
}

fn load_wave_state() -> Option<WaveState> {
    let text = std::fs::read_to_string(crate::config::dir().join("wave.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let str_at = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string();
    Some(WaveState {
        uid: str_at("uid"),
        session: str_at("session"),
        last: str_at("last"),
        at: v.get("at").and_then(|x| x.as_u64()).unwrap_or(0),
        seeds: v.get("seeds").and_then(|seeds| serde_json::from_value(seeds.clone()).ok())
            .filter(|seeds: &Vec<String>| personal_wave_seeds(seeds)),
    })
}

fn choose_personal_session(
    session: WaveSession,
    saved: Option<Vec<String>>,
    load_remote: impl FnOnce() -> Option<Vec<String>>,
) -> (WaveSession, Option<Vec<String>>) {
    if matches!(session, WaveSession::Next(_)) {
        return (session, saved);
    }
    let remote = load_remote();
    let changed = remote.as_ref().zip(saved.as_ref()).is_some_and(|(remote, saved)| {
        remote.len() != saved.len() || remote.iter().any(|seed| !saved.contains(seed))
    });
    let session = if changed && matches!(session, WaveSession::Clone(_)) { WaveSession::New } else { session };
    (session, remote.or(saved))
}

/// Где звучит трек — для `/plays`, в тех же полях, что у оригинала.
#[derive(Clone)]
struct PlayContext {
    from: String,
    context: &'static str,
    item: Option<String>,
    playlist: Option<String>,
    /// Сессия волны; пустая у списков.
    session: String,
}

/// Одно прослушивание трека: сколько его реально слушали, была ли пауза и перемотка.
/// Уходит в `/plays`, когда трек сменился.
struct Listen {
    track: Track,
    ctx: PlayContext,
    play_id: String,
    add_time: String,
    start: String,
    played: f64,
    since: Option<Instant>,
    pause: bool,
    seek: bool,
    repeated: bool,
}

impl Listen {
    fn played(&self) -> f64 {
        self.played + self.since.map(|s| s.elapsed().as_secs_f64()).unwrap_or(0.0)
    }

    fn stop(&mut self) {
        if let Some(s) = self.since.take() {
            self.played += s.elapsed().as_secs_f64();
        }
    }

    fn go(&mut self) {
        self.since.get_or_insert_with(Instant::now);
    }
}

/// Случайные 128 бит без отдельной зависимости: sha256 от времени, счётчика и pid.
fn random_u128() -> u128 {
    use sha2::{Digest, Sha256};
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let h = Sha256::digest(format!("{t}:{n}:{}", std::process::id()));
    u128::from_le_bytes(h[..16].try_into().unwrap())
}

/// uuid v4, как `playId` у оригинала.
fn uuid4() -> String {
    let mut b = random_u128().to_be_bytes();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// Трек, который качается, и декодер, уже прочитавший его начало.
type Audio = (Arc<Buf>, Decoder);

struct PreparedMix {
    plan: crate::crossfade::Plan,
    intro: Option<Decoder>,
    style: Option<crate::crossfade::advanced::Style>,
}

struct MixProbe {
    gen: u64,
    next: String,
    seconds: u8,
    advanced: bool,
    _life: Arc<()>,
    started: Instant,
    pending: Option<Receiver<Option<PreparedMix>>>,
    prepared: Option<PreparedMix>,
}

fn overlap_headroom(out: &Arc<Buf>, next: &Arc<Buf>, plan: &crate::crossfade::Plan, intro: Option<&Decoder>) -> Option<[u8; 8]> {
    let length = plan.end - plan.start;
    let slices = (length * 80.0).ceil().max(1.0) as usize;
    let hold = (plan.lead_in * 1000.0).round() as u16;
    let fade = ((length * 1000.0).round() as i32 - i32::from(hold)).max(1);
    let peaks = |buf: &Arc<Buf>, position: f32, direction: i32, preview: Option<&Decoder>| {
        let mut src = Decoder::new(buf.reader()).ok()?;
        if position > 0.0 { src.try_seek(Duration::from_secs_f32(position)).ok()?; }
        if let Some(prepared) = preview { src.preview_intro(prepared); }
        let (rate, ch) = (src.sample_rate(), usize::from(src.channels()));
        let control = crate::crossfade::Control::default();
        control.start(direction * fade, hold, plan.mix);
        let mut audio = Eq::new(src, Default::default(), control);
        let count = (length * rate as f32).round() as usize;
        let mut result = Vec::with_capacity(slices);
        for i in 0..slices {
            let frames = (i+1) * count / slices - i * count / slices;
            let peak = audio.by_ref().take(frames * ch).fold(0.0_f32, |p,x| p.max(x.abs()));
            result.push(peak);
        }
        Some(result)
    };
    let a = peaks(out, plan.start, -1, None)?;
    let b = peaks(next, plan.cue, 1, intro)?;
    let mut trim = [0u8; 8];
    for (i, (&a, &b)) in a.iter().zip(&b).enumerate() {
        let required = (1.0 - 0.98 / (a+b).max(0.001)).clamp(0.0, 0.45);
        let slot = i * trim.len() / slices;
        trim[slot] = trim[slot].max((required * 255.0).ceil() as u8);
    }
    let raw = trim;
    for (i, t) in trim.iter_mut().enumerate() {
        *t = raw[i.saturating_sub(1)..=(i+1).min(7)].iter().copied().max().unwrap_or(0);
    }
    Some(trim)
}

struct MixContext {
    duration: f32,
    next_duration: f32,
    position: f32,
}

impl MixProbe {
    fn start(gen: u64, next: String, seconds: u8, current: Arc<Buf>, upcoming: Arc<Buf>, context: MixContext) -> Self {
        let MixContext { duration, next_duration, position } = context;
        use crate::crossfade::analysis::{self, Edge, EDGE_SECONDS};
        let advanced = crate::crossfade::models::ready();
        let life = Arc::new(());
        let alive = Arc::downgrade(&life);
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            if advanced {
                match crate::crossfade::advanced::prepare(&current, &upcoming, duration, next_duration, position, seconds, || alive.strong_count() > 0) {
                    Ok(mix) => {
                        let _ = send.send(Some(PreparedMix { plan: mix.plan, intro: Some(mix.intro), style: Some(mix.style) }));
                        return;
                    }
                    Err(error) => log(format!("расширенный автомикс, обычный переход: {error}")),
                }
            }
            if alive.strong_count() == 0 { return; }
            let edge = |buf: &Arc<Buf>, start: f32| {
                let mut decoder = Decoder::new(buf.reader()).ok()?;
                if start > 0.0 { decoder.try_seek(Duration::from_secs_f32(start)).ok()?; }
                let rate = decoder.sample_rate();
                let channels = decoder.channels();
                Edge::read(decoder, rate, channels, start)
            };
            let plan = edge(&current, (duration - EDGE_SECONDS).max(0.0)).and_then(|out| {
                let incoming = edge(&upcoming, 0.0)?;
                let mut plan = analysis::plan(&out, &incoming, duration, next_duration, seconds)?;
                let prepare = || {
                    let mut source = Decoder::new(upcoming.reader()).ok()?;
                    if plan.cue > 0.0 { source.try_seek(Duration::from_secs_f32(plan.cue)).ok()?; }
                    if let Some(tempo) = plan.tempo { source.match_tempo(tempo) } else { Some(source) }
                };
                let edited = plan.cue > 0.0 || plan.tempo.is_some();
                let intro = if edited { prepare() } else { None };
                if edited && intro.is_none() {
                    plan = crate::crossfade::Plan::basic(seconds, duration, next_duration);
                }
                if let Some(trim) = overlap_headroom(&current, &upcoming, &plan, intro.as_ref()) {
                    plan.mix.trim = trim;
                }
                Some(PreparedMix { plan, intro, style: None })
            });
            let _ = send.send(plan);
        });
        Self { gen, next, seconds, advanced, _life: life, started: Instant::now(), pending: Some(receive), prepared: None }
    }

    fn poll(&mut self) {
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(value) => self.prepared = value,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {}
            }
            self.pending = None;
        }
    }
}

/// Имя выхода Windows по умолчанию. На Linux звук идёт в «default», и за сменой устройства
/// там следит PipeWire или PulseAudio.
#[cfg(windows)]
fn default_output_name() -> Option<String> {
    use rodio::cpal::traits::HostTrait;
    use rodio::DeviceTrait;
    rodio::cpal::default_host().default_output_device()?.name().ok()
}

/// Многоканальные выходы Windows (виртуальные 7.1 у гарнитур) искажают f32, а i32 играют чисто: cpal#892.
#[cfg(windows)]
fn open_surround() -> Option<(OutputStream, rodio::OutputStreamHandle)> {
    use rodio::cpal::traits::HostTrait;
    use rodio::cpal::SampleFormat;
    use rodio::DeviceTrait;
    let dev = rodio::cpal::default_host().default_output_device()?;
    let def = dev.default_output_config().ok()?;
    if def.channels() <= 2 || def.sample_format() == SampleFormat::I32 {
        return None;
    }
    let rate = def.sample_rate();
    let cfg = dev
        .supported_output_configs()
        .ok()?
        .find(|c| c.sample_format() == SampleFormat::I32 && c.channels() == def.channels() && c.min_sample_rate() <= rate && rate <= c.max_sample_rate())?
        .with_sample_rate(rate);
    let out = OutputStream::try_from_device_config(&dev, cfg).ok()?;
    log(format!("аудиовыход: {} каналов, i32", def.channels()));
    Some(out)
}

fn open_output() -> Result<(OutputStream, rodio::OutputStreamHandle), rodio::StreamError> {
    #[cfg(windows)]
    if let Some(out) = open_surround() {
        return Ok(out);
    }
    OutputStream::try_default()
}

/// `api` нужен только для треков Яндекса: SoundCloud и YouTube играют и без входа в Яндекс.
fn load_track(api: Option<&Api>, t: &Track, enabled: bool, budget: Duration) -> Res<Audio> {
    // SoundCloud: fMP4-поток из чанков по 16 КБ (или готовый буфер из кэша) — декодер стартует, не дожидаясь конца файла.
    if let Some(id) = t.id.strip_prefix("sc:") {
        let buf = crate::sc::track_stream(id)?;
        let dec = Decoder::new_buffered(buf.clone()).map_err(|e| format!("не удалось декодировать: {e}"))?;
        return Ok((buf, dec));
    }
    // YouTube Music: аудио itag 140 (m4a) через googlevideo, трафик — прокси Hiddify.
    if let Some(id) = t.id.strip_prefix("yt:") {
        let buf = crate::yt::track_stream(id)?;
        let dec = Decoder::new_buffered(buf.clone()).map_err(|e| format!("не удалось декодировать: {e}"))?;
        return Ok((buf, dec));
    }
    // ВКонтакте: прямой mp3 или HLS (AES-128 + MPEG-TS → ADTS/MP3).
    if let Some(id) = t.id.strip_prefix("vk:") {
        let buf = crate::vk_stream::track_stream(id)?;
        let dec = Decoder::new_buffered(buf.clone()).map_err(|e| format!("не удалось декодировать: {e}"))?;
        return Ok((buf, dec));
    }
    let Some(api) = api else { return Err("Нужен вход в Яндекс Музыку".into()) };
    crate::anticensor::resolve(&t.id, enabled && crate::api::allow_explicit(), budget, || load_original(api, t))
}

fn load_original(api: &Api, t: &Track) -> Res<Audio> {
    if t.catalog_only { return Err("Запись недоступна в каталоге".into()); }
    let url = api.stream_url(&t.id)?;
    let buf = Buf::download(api.open(&url)?, None).map_err(|e| e.to_string())?;
    let dec = Decoder::new(buf.reader()).map_err(|e| format!("не удалось декодировать: {e}"))?;
    Ok((buf, dec))
}

/// Перемешивание без лишних зависимостей (xorshift от времени).
pub fn shuffle<T>(v: &mut [T]) {
    let mut x = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
        | 1;
    for i in (1..v.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.swap(i, (x % (i as u64 + 1)) as usize);
    }
}

enum End {
    Finished,
    Skip,
    Dislike,
    /// Волну запустили заново: пропуск, но очередь уже свежая.
    Restart,
}

struct ListPlay {
    deferred: VecDeque<Track>,
    all: Arc<[Track]>,
    after: After,
}

struct Overlap {
    track_id: String,
    sink: Sink,
    control: crate::crossfade::Control,
    tempo: Option<crate::crossfade::tempo::Tempo>,
    outgoing: Option<(f32,crate::crossfade::tempo::Tempo,f32)>,
    cue: f32,
    buffer: Arc<Buf>,
    duration: Duration,
    media_seconds: f32,
    rendered: bool,
}

struct Engine {
    tx: Sender<Msg>,
    bg: Sender<Job>,
    shared: Arc<Mutex<Shared>>,
    likes: Likes,
    account_generation: u64,
    changed_likes: std::collections::HashMap<String, bool>,
    pending_likes: HashSet<String>,
    notify: Notify,
    eq: Arc<EqParams>,
    audio: Option<(OutputStream, rodio::OutputStreamHandle, Sink)>,
    /// Прошлый sink: коротко догасает после смены трека, потом отпускается.
    retiring: Option<(Sink, Instant)>,
    fade: crate::crossfade::Control,
    crossfade_seconds: u8,
    song_tempo: Option<crate::crossfade::tempo::Tempo>,
    song_cue: f32,
    media_seconds: f32,
    overlap: Option<Overlap>,
    mix_probe: Option<MixProbe>,
    next_tick: Duration,
    /// Выход Windows по умолчанию, на котором открыт звук (обновляет audio-watch).
    #[cfg(windows)]
    out_name: Option<String>,
    #[cfg(windows)]
    output_known: bool,
    /// Выход пропал посреди трека: с этого места трек продолжится по Play.
    held_pos: Option<f32>,
    /// Выход пропал, пока трек играл: когда устройство появится, продолжим само.
    resume_pending: bool,
    api: Option<Api>,
    uid: String,
    source: Source,
    list: Option<ListPlay>,
    queue: VecDeque<Track>,
    history: Vec<Track>,
    current: Option<Track>,
    current_buf: Option<Arc<Buf>>,
    batch_id: String,
    /// Сессия ротора текущей волны; radioStarted уходит в неё, когда она появится.
    session: String,
    radio_started_pending: bool,
    /// Пропуски и дослушанные треки, которые уйдут со следующим запросом треков волны.
    deferred: Vec<serde_json::Value>,
    /// Станция, для которой уже проверена сохранённая сессия «Моей волны».
    played_station: String,
    /// Сессия «Моей волны» с прошлого запуска уже подхвачена (или не нашлась).
    wave_restored: bool,
    personal_seeds: Option<Vec<String>>,
    /// Сессия с прошлого запуска: первый пакет берётся её клоном, как у оригинала.
    clone_pending: bool,
    /// Последний трек волны с прошлого запуска — queue для клона.
    restore_last: Option<String>,
    /// Текущее прослушивание для `/plays`.
    listen: Option<Listen>,
    fetching: bool,
    batch_gen: u64,
    retry_at: Option<Instant>,
    rules: crate::playback_rules::PlaybackRules,
    wave_history: crate::playback_rules::WaveHistory,
    recorded_current: bool,
    empty_batches: u8,
    filtered_cursor: Option<String>,
    gen: u64,
    loaded: bool,
    paused: bool,
    volume: f32,
    repeat: Repeat,
    shuffle: bool,
    prefetch: Option<(String, Audio)>,
    prefetching: Option<String>,
    prefetch_revision: u64,
    prefetch_failure: Option<(String, Instant, u8)>,
    anticensor: bool,
    errors_in_row: u32,
    retry_current: bool,
    was_playing: bool,
}

impl Engine {
    fn new(tx: Sender<Msg>, shared: Arc<Mutex<Shared>>, likes: Likes, notify: Notify, eq: Arc<EqParams>) -> Self {
        // Фидбек и лайки — по порядку в отдельном потоке, чтобы не блокировать плеер.
        let (bg, bg_rx) = mpsc::channel::<Job>();
        thread::Builder::new()
            .name("bg".into())
            .spawn(move || {
                for job in bg_rx {
                    job();
                }
            })
            .expect("bg thread");
        Engine {
            tx,
            bg,
            shared,
            likes,
            account_generation: 0,
            changed_likes: Default::default(),
            pending_likes: Default::default(),
            notify,
            eq,
            audio: None,
            retiring: None,
            fade: Default::default(),
            crossfade_seconds: 0,
            song_tempo: None,
            song_cue: 0.0,
            media_seconds: 0.0,
            overlap: None,
            mix_probe: None,
            next_tick: Duration::from_millis(200),
            #[cfg(windows)]
            out_name: None,
            #[cfg(windows)]
            output_known: false,
            held_pos: None,
            resume_pending: false,
            api: None,
            uid: String::new(),
            source: Source::Wave,
            list: None,
            queue: VecDeque::new(),
            history: Vec::new(),
            current: None,
            current_buf: None,
            batch_id: String::new(),
            session: String::new(),
            radio_started_pending: false,
            deferred: Vec::new(),
            played_station: String::new(),
            wave_restored: false,
            personal_seeds: None,
            clone_pending: false,
            restore_last: None,
            listen: None,
            fetching: false,
            batch_gen: 0,
            retry_at: None,
            rules: Default::default(),
            wave_history: Default::default(),
            recorded_current: false,
            empty_batches: 0,
            filtered_cursor: None,
            gen: 0,
            loaded: false,
            paused: true,
            volume: 0.6,
            repeat: Repeat::Off,
            shuffle: false,
            prefetch: None,
            prefetching: None,
            prefetch_revision: 0,
            prefetch_failure: None,
            anticensor: true,
            errors_in_row: 0,
            retry_current: false,
            was_playing: false,
        }
    }

    fn run(mut self, rx: Receiver<Msg>) {
        // Опрос аудиовыхода — в отдельном потоке: cpal/WASAPI может залипнуть после отключения
        // наушников, и тогда движок перестаёт обрабатывать команды (не переключаются треки).
        #[cfg(windows)]
        {
            let tx = self.tx.clone();
            let _ = thread::Builder::new().name("audio-watch".into()).spawn(move || {
                let first = default_output_name();
                if tx.send(Msg::Output(first)).is_err() { return; }
                loop {
                    thread::sleep(Duration::from_secs(1));
                    let name = default_output_name();
                    if tx.send(Msg::Output(name)).is_err() { break; }
                }
            });
        }
        loop {
            match rx.recv_timeout(self.next_tick) {
                Ok(msg) => {
                    self.handle(msg);
                    self.sync();
                    (self.notify)();
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.tick();
        }
    }

    // ---------- вспомогательное ----------

    fn sh(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }

    fn sink(&self) -> Option<&Sink> {
        self.audio.as_ref().map(|(_, _, s)| s)
    }

    /// Новый пустой Sink на том же устройстве; старый просто отпускаем.
    /// `Sink::clear()` ждёт аудио-колбэк бесконечно (если устройство сменилось или колбэк
    /// завис на чтении из сети) и вешал весь движок — поэтому только drop.
    fn fresh_sink(&mut self) {
        let Some((_, handle, sink)) = &mut self.audio else { return };
        let Ok(new_sink) = Sink::try_new(handle) else { return };
        // Sink стартует с громкостью 1.0 — повтор трека (replay) иначе бьёт на максимум.
        new_sink.set_volume(self.volume * self.volume);
        // Старый звук не обрываем: короткий фейд-аут на его управлении, и sink доживает
        // до конца фейда в `retiring`. Новый трек получает своё управление с фейд-ином.
        self.fade.start(-FADE_MS, 0, Default::default());
        let old = std::mem::replace(sink, new_sink);
        self.retiring = Some((old, Instant::now() + Duration::from_millis(FADE_MS as u64 + 40)));
        self.fade = Default::default();
        self.fade.start(FADE_MS, 0, Default::default());
    }

    fn ensure_audio(&mut self) -> bool {
        if self.audio.is_none() {
            match open_output() {
                Ok((stream, handle)) => match Sink::try_new(&handle) {
                    Ok(sink) => self.audio = Some((stream, handle, sink)),
                    Err(e) => log(format!("sink: {e}")),
                },
                Err(e) => log(format!("audio device: {e}")),
            }
        }
        self.audio.is_some()
    }

    fn pos(&self) -> f32 {
        if let Some(overlap) = &self.overlap {
            if let Some((start,tempo,skip)) = overlap.outgoing {
                return start+tempo.media_time(skip+overlap.sink.get_pos().as_secs_f32());
            }
        }
        match self.sink() {
            Some(s) => {
                let output = s.get_pos().as_secs_f32();
                self.song_cue + self.song_tempo.map_or(output, |tempo| tempo.media_time(output))
            }
            None => self.held_pos.unwrap_or(0.0),
        }
    }

    /// Звук открыт на одном устройстве и сам за выходом Windows не переходит. Имя выхода по
    /// умолчанию присылает фоновый поток (audio-watch): сменился или пропал — переоткрываем.
    #[cfg(windows)]
    fn output_event(&mut self, now: Option<String>) {
        if !self.output_known {
            self.output_known = true;
            self.out_name = now;
            return;
        }
        if now == self.out_name {
            // Выход не открылся с первого раза (устройство ещё просыпается) — пробуем ещё.
            if self.resume_pending && self.loaded && self.audio.is_none() && now.is_some() {
                let pos = self.held_pos.unwrap_or_else(|| self.pos());
                self.paused = false;
                if !self.restore_at(pos) {
                    self.paused = true;
                }
            }
            return;
        }
        log(format!("аудиовыход: {} → {}", self.out_name.as_deref().unwrap_or("нет"), now.as_deref().unwrap_or("нет")));
        let pos = self.pos();
        self.cancel_overlap();
        self.audio = None;
        self.out_name = now.clone();
        if !self.loaded {
            if self.retry_current && now.is_some() {
                self.paused = false;
                self.errors_in_row = 0;
                self.start_current();
            }
            return;
        }
        if now.is_none() {
            // Выхода нет: ставим на паузу, но помним, что трек играл —
            // когда устройство появится, продолжим сами.
            self.held_pos = Some(pos);
            if !self.paused {
                self.resume_pending = true;
                self.paused = true;
                if let Some(l) = &mut self.listen {
                    l.stop();
                    l.pause = true;
                }
            }
            (self.notify)();
            return;
        }
        if self.resume_pending {
            self.paused = false;
        }
        if !self.restore_at(pos) {
            self.held_pos = Some(pos);
            if !self.paused {
                self.paused = true;
                if let Some(l) = &mut self.listen {
                    l.stop();
                    l.pause = true;
                }
            }
            (self.notify)();
        }
    }

    /// Открыть выход заново и продолжить текущий трек из скачанного буфера с места `pos`.
    /// Декодер ищет позицию в фоне (чтение из сети не блокирует движок).
    fn restore_at(&mut self, pos: f32) -> bool {
        if self.current_buf.is_none() || !self.ensure_audio() {
            return false;
        }
        self.resume_from_buf(pos)
    }

    /// Перечитать текущий трек из `current_buf` с позиции `pos` в фоновом потоке.
    fn resume_from_buf(&mut self, pos: f32) -> bool {
        let Some(buf) = self.current_buf.clone() else { return false };
        self.gen += 1;
        self.song_cue = 0.0; self.song_tempo = None;
        self.loaded = false;
        self.sh().loading = true;
        if let Some(sink) = self.sink() { sink.pause(); }
        let gen = self.gen;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let mut cue = 0.0;
            let res = (|| -> Result<Audio, String> {
                let mut decoder = Decoder::new(buf.reader()).map_err(|e| e.to_string())?;
                if pos > 0.0 {
                    let end = decoder.total_duration().map_or(pos, |d| (d.as_secs_f32() - 0.05).max(0.0));
                    cue = pos.min(end);
                    if decoder.try_seek(Duration::from_secs_f32(cue)).is_err() {
                        cue = 0.0;
                        decoder = Decoder::new(buf.reader()).map_err(|e| e.to_string())?;
                    }
                }
                Ok((buf, decoder))
            })();
            let _ = tx.send(Msg::Audio { gen, res, cue, resume: Some(pos) });
        });
        true
    }

    fn error(&self, e: impl Into<String>) {
        let e = e.into();
        log(format!("error: {e}"));
        self.sh().error = Some((e, Instant::now()));
        (self.notify)();
    }

    fn feedback(&mut self, kind: &'static str, track: Option<&Track>, played: Option<f64>) {
        self.send_feedback(kind, track, played, true);
    }

    /// `from` волны, как у оригинала: «Моя волна» с главной или волна по исполнителю, альбому…
    fn rotor_from(&self) -> String {
        match &self.source {
            Source::Seed { .. } | Source::Wheel { .. } | Source::SharedWave { .. } => match self.source.station() {
                Some(station) if station != WAVE => format!("desktop-radio-{}-default", station.replace(':', "-")),
                _ => WAVE_FROM.to_string(),
            },
            _ => WAVE_FROM.to_string(),
        }
    }

    /// Фидбек волне. Пропуск, дизлайк и «дослушал» при `defer` ждут следующего запроса треков
    /// и уходят вместе с ним, как у оригинала; «назад» он отправляет сразу.
    fn send_feedback(&mut self, kind: &'static str, track: Option<&Track>, played: Option<f64>, defer: bool) {
        // У треков SoundCloud нет станции в Яндексе: API отвечает 400 на `sc:`-id.
        let is_sc = |t: &Track| t.id.starts_with("sc:") || t.id.starts_with("yt:") || t.id.starts_with("vk:");
        if track.is_some_and(is_sc) || self.current.as_ref().is_some_and(is_sc) {
            return;
        }
        let Some(station) = self.source.station().map(String::from) else { return };
        let Some(api) = self.api.clone() else { return };
        if self.session.is_empty() && kind == "radioStarted" {
            self.radio_started_pending = true;
            return;
        }
        // Фидбек идёт с пакетом самого трека: следующий пакет часто приходит, пока доигрывает прошлый.
        let batch = track
            .map(|t| t.batch_id.clone())
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| self.batch_id.clone());
        let length = track
            .filter(|t| kind == "trackFinished" && t.duration_ms > 0)
            .map(|t| t.duration_ms as f64 / 1000.0);
        let track = track.map(|t| t.full_id());
        let session = self.session.clone();
        let from = self.rotor_from();
        if session.is_empty() {
            if self.source.private_wave() {
                return;
            }
            let _ = self.bg.send(Box::new(move || {
                if let Err(e) = api.feedback(&station, kind, track.as_deref(), played, &batch, &from) {
                    log(format!("feedback {kind}: {e}"));
                }
            }));
            return;
        }
        let body = crate::api::session_event(kind, track.as_deref(), played, length, &batch, &from);
        if defer && matches!(kind, "skip" | "dislike" | "trackFinished") {
            self.deferred.push(body);
            return;
        }
        let _ = self.bg.send(Box::new(move || {
            if let Err(e) = api.session_feedback(&session, &body) {
                log(format!("feedback {kind}: {e}"));
            }
        }));
    }

    /// Отложенные фидбеки, которые не ушли с запросом треков, отправляются отдельно.
    fn flush_feedback(&mut self) {
        if self.deferred.is_empty() {
            return;
        }
        let list = std::mem::take(&mut self.deferred);
        let (Some(api), false) = (self.api.clone(), self.session.is_empty()) else { return };
        let session = self.session.clone();
        let _ = self.bg.send(Box::new(move || {
            for body in list {
                if let Err(e) = api.session_feedback(&session, &body) {
                    log(format!("feedback: {e}"));
                }
            }
        }));
    }

    /// Контекст `/plays` для трека, который сейчас заиграл.
    fn play_context(&self) -> PlayContext {
        let radio = |from: String, item: &str| PlayContext {
            from,
            context: "radio",
            item: Some(item.to_string()),
            playlist: None,
            session: self.session.clone(),
        };
        let list = |from: &str, context: &'static str, item: Option<String>, playlist: Option<String>| PlayContext {
            from: from.to_string(),
            context,
            item,
            playlist,
            session: String::new(),
        };
        match &self.source {
            Source::Wave => radio(WAVE_FROM.to_string(), WAVE),
            Source::Seed { station, .. } => radio(self.rotor_from(), station),
            Source::Wheel { .. } | Source::SharedWave { .. } => radio(self.rotor_from(), self.source.station().unwrap_or(WAVE)),
            Source::List { kind, id, .. } => match kind {
                ListKind::Album => list("desktop-album-album-default", "album", Some(id.clone()), None),
                ListKind::Artist => list("desktop-artist-artist-default", "artist", Some(id.clone()), None),
                ListKind::Playlist => list("desktop-playlist-playlist-default", "playlist", Some(id.clone()), Some(id.clone())),
                ListKind::Likes => {
                    let likes = format!("{}:3", self.uid);
                    list("desktop-playlist-playlist-default", "playlist", Some(likes.clone()), Some(likes))
                }
                ListKind::Tracks if id == "search" => list("desktop-search-search-default", "search", None, None),
                ListKind::Tracks => list("desktop-other-other-default", "other", None, None),
            },
        }
    }

    /// Трек стал текущим: новое прослушивание. Время слушания идёт, только когда трек звучит.
    fn begin_listen(&mut self, track: &Track, repeated: bool) {
        let ctx = self.play_context();
        let radio = ctx.context == "radio";
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        self.listen = Some(Listen {
            track: track.clone(),
            ctx,
            play_id: uuid4(),
            add_time: format!("{:016}-{}", random_u128() % 10_000_000_000_000_000, ms.div_ceil(1000)),
            start: crate::api::iso_now(),
            played: 0.0,
            since: (self.loaded && !self.paused).then(Instant::now),
            pause: false,
            // В волне оригинал всегда шлёт seek: при старте трека плеер ставит его на начало.
            seek: radio,
            repeated,
        });
    }

    /// Трек сменился: фидбек волне (если нужен) и запись в `/plays`, как у оригинала.
    /// Второй раз для того же прослушивания ничего не шлёт.
    fn end_current(&mut self, fb: Option<&'static str>, defer: bool, reason: &'static str) {
        let Some(mut l) = self.listen.take() else { return };
        l.stop();
        let len = l.track.duration_ms as f64 / 1000.0;
        let near = |x: f64| if (len - x).abs() < 0.5 { len } else { round3(x) };
        let played = near(l.played());
        let end = if reason == "finish" { len } else { near(self.pos() as f64) };
        if let Some(kind) = fb {
            let t = l.track.clone();
            self.send_feedback(kind, Some(&t), Some(played), defer);
        }
        if self.source.private_wave() {
            return;
        }
        let (Some(api), false) = (self.api.clone(), self.uid.is_empty()) else { return };
        let t = &l.track;
        let mut play = serde_json::json!({
            "playId": l.play_id,
            "from": l.ctx.from,
            "totalPlayedSeconds": played,
            "endPositionSeconds": end,
            "trackLengthSeconds": len,
            "timestamp": crate::api::iso_now(),
            "context": l.ctx.context,
            "contextItem": l.ctx.item,
            "addTracksToPlayerTime": l.add_time,
            "fromCache": false,
            "isRestored": false,
            "audioAuto": "none",
            "audioOutputName": "Динамик",
            "audioOutputType": "Speaker",
            "trackId": t.id,
            "seek": l.seek,
            "pause": l.pause,
            "startTimestamp": l.start,
            "maxPlayerStage": "play",
            "isRepeated": l.repeated,
            "changeReason": reason,
            "isLivePlayableIndex": l.ctx.context == "radio",
        });
        if let Some(a) = &t.album_id {
            play["albumId"] = a.clone().into();
        }
        if let Some(p) = &l.ctx.playlist {
            play["playlistId"] = p.clone().into();
        }
        if l.ctx.context == "radio" {
            let batch = if t.batch_id.is_empty() { self.batch_id.clone() } else { t.batch_id.clone() };
            play["radioSessionId"] = l.ctx.session.clone().into();
            play["batchId"] = batch.into();
            play["isFromAutoflow"] = false.into();
            play["isFromPumpkin"] = false.into();
        }
        let uid = self.uid.clone();
        let _ = self.bg.send(Box::new(move || {
            if let Err(e) = api.plays(&uid, &play) {
                log(format!("plays: {e}"));
            }
        }));
    }

    /// queue для следующего пакета, как у оригинала: трек, на котором сменился трек, и тот,
    /// что заиграл после него. Всю историю оригинал туда не кладёт.
    fn rotor_queue(&self) -> Vec<String> {
        let mut q: Vec<String> = self.history.last().filter(|t| !t.batch_id.is_empty()).map(|t| t.full_id()).into_iter().collect();
        if let Some(c) = &self.current {
            q.push(c.full_id());
        }
        q.extend(self.filtered_cursor.iter().cloned());
        q
    }

    fn stop_audio(&mut self) {
        self.retry_current = false;
        self.song_cue = 0.0; self.song_tempo = None;
        self.drop_overlap();
        self.fresh_sink();
        self.loaded = false;
        self.held_pos = None;
        self.resume_pending = false;
    }

    fn clear_queue(&mut self) {
        self.cancel_overlap();
        self.flush_feedback();
        self.queue.clear();
        self.prefetch = None;
        self.prefetching = None;
        self.prefetch_revision += 1;
        self.prefetch_failure = None;
        self.fetching = false;
        self.batch_gen += 1;
        self.retry_at = None;
        self.empty_batches = 0;
        self.filtered_cursor = None;
        self.batch_id.clear();
        self.session.clear();
    }

    fn reset_account(&mut self) {
        self.reset();
        self.account_generation += 1;
        self.changed_likes.clear();
        self.pending_likes.clear();
        self.sh().like_notice = None;
        self.likes.lock().unwrap().clear();
        self.sh().likes_revision += 1;
    }

    fn reset(&mut self) {
        self.stop_audio();
        self.gen += 1;
        self.paused = true;
        self.errors_in_row = 0;
        self.clear_queue();
        self.history.clear();
        self.listen = None;
        self.played_station.clear();
        self.wave_restored = false;
        self.personal_seeds = None;
        self.clone_pending = false;
        self.restore_last = None;
        self.current = None;
        self.current_buf = None;
        self.list = None;
        self.source = Source::Wave;
        let mut s = self.sh();
        s.track = None;
        s.source = Source::Wave;
        s.loading = false;
    }

    fn set_source(&mut self, src: Source) {
        if src.private_wave() || self.source.private_wave() {
            self.history.clear();
            self.played_station.clear();
            self.gen += 1;
            self.stop_audio();
            self.current = None;
            self.current_buf = None;
            self.sh().track = None;
        }
        self.source = src.clone();
        self.sh().source = src;
    }

    /// Состояние движка → Shared для UI.
    fn sync(&mut self) {
        let playing = self.loaded && !self.paused && self.sink().map(|s| !s.is_paused()).unwrap_or(false);
        let pos = if self.loaded { self.pos() } else { 0.0 };
        let upcoming = self.queue.iter().take(30);
        let mut s = self.shared.lock().unwrap();
        s.playing = playing;
        s.position = pos;
        s.volume = self.volume;
        s.repeat = self.repeat;
        s.shuffle = self.shuffle;
        if !upcoming.clone().eq(s.upcoming.iter()) {
            s.upcoming = upcoming.cloned().collect();
        }
    }

    // ---------- главный цикл ----------

    fn tick(&mut self) {
        self.next_tick = Duration::from_millis(200);
        if self.retiring.as_ref().is_some_and(|(_, at)| Instant::now() >= *at) {
            self.retiring = None;
        }
        if let Some(probe) = &mut self.mix_probe {
            probe.poll();
            if probe.pending.is_none() && (probe.gen != self.gen || probe.seconds != self.crossfade_seconds || probe.advanced != crate::crossfade::models::ready()
                || self.queue.front().is_none_or(|track| track.id != probe.next)) {
                self.mix_probe = None;
            }
        }
        if let Some(at) = self.retry_at {
            if Instant::now() >= at {
                self.retry_at = None;
                self.fetch_batch();
            }
        }
        if self.overlap.as_ref().is_some_and(|overlap| self.queue.front().is_none_or(|t| t.id != overlap.track_id)) {
            self.cancel_overlap();
        }
        if self.loaded && !self.paused && (self.sink().is_some_and(Sink::empty) && !self.overlap.as_ref().is_some_and(|o| o.rendered)
            || self.overlap.as_ref().is_some_and(|o| o.sink.get_pos() >= o.duration)) {
            if self.current_buf.as_ref().is_some_and(|buf| buf.replacement && buf.failed()) && self.overlap.is_none() {
                let position = self.sh().position;
                self.restart_original(position);
                return;
            }
            if self.repeat == Repeat::One && self.current_buf.is_some() {
                if let Some(l) = &mut self.listen {
                    l.repeated = true;
                }
                self.end_current(None, true, "finish");
                if self.replay() {
                    if let Some(t) = self.current.clone() {
                        self.begin_listen(&t, false);
                    }
                    return;
                }
            }
            self.advance(End::Finished);
            self.sync();
            (self.notify)();
            return;
        }
        if self.crossfade_seconds > 0 && self.loaded && !self.paused && self.repeat != Repeat::One && self.overlap.is_none() {
            self.begin_overlap();
        }
        self.sync();
        if self.loaded && self.prefetch.is_none() && self.prefetching.is_none() {
            self.prefetch_next();
        }
        let playing = self.sh().playing;
        if playing != self.was_playing {
            self.was_playing = playing;
            (self.notify)();
        }
    }

    fn replay(&mut self) -> bool {
        let Some(buf) = self.current_buf.clone() else { return false };
        let Ok(src) = Decoder::new(buf.reader()) else { return false };
        self.song_cue = 0.0; self.song_tempo = None;
        self.fresh_sink();
        let src = Eq::new(src, self.eq.clone(), self.fade.clone());
        if let Some(sink) = self.sink() {
            sink.append(src);
            sink.play();
        }
        true
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Cmd(c) => self.cmd(c),
            Msg::Likes(session, res) => {
                if session != self.account_generation { return; }
                match res {
                    Ok(ids) => self.merge_likes(ids),
                    Err(e) => log(format!("likes: {e}")),
                }
            }
            Msg::LikeSaved { session, track, liked, result } => {
                let id = track.id.clone();
                if session != self.account_generation { return; }
                self.pending_likes.remove(&id);
                match result {
                    Ok(()) => {
                        self.changed_likes.insert(id, liked);
                        let mut state = self.sh();
                        state.library_revision += 1;
                        state.like_notice = Some((Arc::new(track), liked));
                    }
                    Err(e) => {
                        self.set_liked(&id, !liked);
                        self.error(format!("Лайк не сохранился: {e}"));
                    }
                }
            }
            Msg::Batch { res, mut feedbacks, replace, gen } => {
                if gen != self.batch_gen {
                    return;
                }
                self.fetching = false;
                match res {
                    Ok(b) => self.on_batch(b, replace),
                    Err(e) => {
                        feedbacks.append(&mut self.deferred);
                        self.deferred = feedbacks;
                        self.error(format!("Не удалось получить треки волны: {e}"));
                        self.retry_at = Some(Instant::now() + Duration::from_secs(5));
                    }
                }
            }
            Msg::WaveFilters { source, res, gen, finish } => {
                if gen != self.batch_gen {
                    finish(Err("Текущая волна изменилась".into()));
                    return;
                }
                finish(res.map(|batch| {
                    self.start_wave(source, false);
                    self.on_batch(batch, true);
                }));
            }
            Msg::Audio { gen, res, cue, resume } => {
                if gen == self.gen {
                    match res {
                        Ok(b) => {
                            self.song_cue = cue;
                            self.play_loaded(b);
                        }
                        Err(e) if resume.is_some() => {
                            // Не удалось перечитать поток после перемотки/возврата устройства:
                            // остаёмся на треке и ждём, а не перескакиваем к следующему.
                            self.held_pos = resume;
                            self.paused = true;
                            self.retry_current = true;
                            self.sh().loading = false;
                            self.error(format!("Не удалось продолжить трек: {e}"));
                        }
                        Err(e) => self.on_load_error(e),
                    }
                }
            }
            Msg::Prefetch { id, revision, res } => {
                if revision != self.prefetch_revision || self.prefetching.as_deref() != Some(id.as_str()) { return; }
                self.prefetching = None;
                let waiting = !self.loaded && self.current.as_ref().map(|t| t.id == id).unwrap_or(false);
                if res.is_ok() {
                    self.prefetch_failure = None;
                }
                match res {
                    Ok(b) if waiting => self.play_loaded(b),
                    Ok((buf, _)) if buf.replacement && !(self.anticensor && crate::api::allow_explicit()) => {}
                    Ok(b) if self.queue.front().is_some_and(|t| t.id == id) => self.prefetch = Some((id, b)),
                    Ok(_) => {}
                    Err(e) => {
                        log(format!("prefetch {id}: {e}"));
                        if waiting {
                            self.download_current(None);
                        } else if self.queue.front().is_some_and(|t| t.id == id) {
                            let attempts = self.prefetch_failure.as_ref().filter(|(key, _, _)| key == &id)
                                .map_or(1, |(_, _, n)| n.saturating_add(1));
                            self.prefetch_failure = Some((id, Instant::now() + Duration::from_secs(2 << attempts.min(4)), attempts));
                        }
                    }
                }
            }
            Msg::Output(name) => {
                #[cfg(windows)]
                self.output_event(name);
                #[cfg(not(windows))]
                let _ = name;
            }
            Msg::Error(e) => self.error(e),
        }
    }

    fn cmd(&mut self, c: Cmd) {
        match c {
            Cmd::Login { token, account } => {
                self.reset_account();
                let api = Api::new(&token);
                self.api = Some(api.clone());
                self.uid = account.uid.clone();
                self.wave_history = crate::playback_rules::WaveHistory::load(&crate::config::dir(), &self.uid, crate::config::now_secs());
                {
                    let mut s = self.sh();
                    s.status = Status::Ready;
                    s.uid = account.uid.clone();
                    s.login = account.login;
                    s.has_plus = account.has_plus;
                    s.error = None;
                }
                self.feedback("radioStarted", None, None);
                self.fetch_batch();
                let tx = self.tx.clone();
                let session = self.account_generation;
                thread::spawn(move || {
                    let _ = tx.send(Msg::Likes(session, api.liked_ids(&account.uid)));
                });
            }
            Cmd::Logout => {
                self.reset_account();
                self.api = None;
                self.uid.clear();
                let mut s = self.sh();
                s.status = Status::LoggedOut;
                s.login.clear();
                s.uid.clear();
            }
            Cmd::Resume => self.resume(),
            Cmd::PlayPause if self.paused => self.resume(),
            Cmd::PlayPause => {
                self.paused = true;
                self.resume_pending = false;
                if let Some(l) = &mut self.listen {
                    l.stop();
                    l.pause = true;
                }
                if let Some(sink) = self.sink() { sink.pause(); }
                if let Some(overlap) = &self.overlap { overlap.sink.pause(); }
            }
            Cmd::Next => {
                self.errors_in_row = 0;
                if self.current.is_some() {
                    self.advance(End::Skip);
                }
            }
            Cmd::Prev => { self.cancel_overlap(); self.prev(); }
            Cmd::Seek(sec) => {
                self.cancel_overlap();
                if let Some(l) = &mut self.listen {
                    l.seek = true;
                }
                if self.loaded {
                    // try_seek на потоке движка мог ждать аудио-колбэк/сеть — перечитываем в фоне.
                    let sec = sec.max(0.0);
                    log(format!("seek: sec={sec:.2}"));
                    if !self.resume_from_buf(sec) && self.held_pos.is_some() {
                        self.held_pos = Some(sec);
                    }
                }
            }
            Cmd::Volume(v) => {
                self.volume = v.clamp(0.0, 1.0);
                if let Some(overlap) = &self.overlap { overlap.sink.set_volume(self.volume * self.volume); }
                if let Some(s) = self.sink() {
                    s.set_volume(if self.overlap.as_ref().is_some_and(|o| o.rendered) { 0.0 } else { self.volume * self.volume });
                }
            }
            Cmd::LikeTrack(t) => self.toggle_like(t),
            Cmd::Dislike => {
                // У треков SoundCloud/YouTube нет дизлайка в Яндексе — просто пропускаем.
                let ours = self.current.as_ref().is_some_and(|t| t.id.starts_with("sc:") || t.id.starts_with("yt:") || t.id.starts_with("vk:"));
                if !ours {
                    if let (Some(api), Some(t)) = (self.api.clone(), self.current.as_ref()) {
                        let id = t.full_id();
                        let uid = self.uid.clone();
                        let tx = self.tx.clone();
                        let _ = self.bg.send(Box::new(move || {
                            if let Err(e) = api.dislike(&uid, &id) {
                                let _ = tx.send(Msg::Error(format!("Дизлайк не сохранился: {e}")));
                            }
                        }));
                    }
                }
                self.advance(End::Dislike);
            }
            Cmd::Wave(src) => self.start_wave(src, true),
            Cmd::TrackWave(mut track) => {
                if !crate::api::allow_explicit() && track.explicit {
                    self.error("Треки 18+ можно включить в меню профиля");
                    return;
                }
                self.start_wave(Source::Seed {
                    station: format!("track:{}", track.id),
                    header: "Моя волна по треку".into(),
                    title: track.title.clone(),
                }, false);
                if let Some(previous) = self.current.take() {
                    self.history.push(previous);
                    self.trim_history();
                }
                self.stop_audio();
                track.user_requested = true;
                self.current = Some(track);
                self.start_current();
                self.fetch_batch();
            }
            Cmd::SetWaveFilters { source, finish } => self.request_wave_filters(source, finish),
            Cmd::WaveRoomLeft(id) => {
                if matches!(&self.source, Source::SharedWave { id: current, .. } if current == &id) {
                    self.reset();
                    self.paused = true;
                }
            }
            Cmd::PlayList { source, tracks, start, selected, after } => {
                if tracks.is_empty() {
                    return;
                }
                // Играть нечего: текущий трек не трогаем, а говорим, почему ничего не включилось.
                if !crate::api::allow_explicit() && tracks.iter().all(|t| t.explicit) {
                    self.error("Здесь только треки 18+. Их можно включить в меню профиля");
                    return;
                }
                if !selected && tracks.iter().all(|t| self.rules.blocked_artist(t) || (!crate::api::allow_explicit() && t.explicit)) {
                    self.error("Все треки в этом списке скрыты фильтрами");
                    return;
                }
                self.end_current(Some("skip"), true, "other_track");
                self.clear_queue();
                let start = start.min(tracks.len() - 1);
                self.errors_in_row = 0;
                let wrap = !self.rules.stop_at_end || self.shuffle || self.repeat == Repeat::All;
                self.queue.extend(Self::ordered(&tracks, start..tracks.len()));
                if wrap {
                    self.queue.extend(Self::ordered(&tracks, 0..start));
                }
                self.queue[0].user_requested = selected;
                if self.shuffle {
                    shuffle(&mut self.queue.make_contiguous()[1..]);
                }
                self.list = Some(ListPlay { deferred: VecDeque::new(), all: tracks, after });
                self.set_source(source);
                // Новый список всегда начинает играть, даже если плеер стоял на паузе.
                self.paused = false;
                self.advance(End::Skip);
            }
            Cmd::Jump(i) => {
                if i >= self.queue.len() {
                    return;
                }
                let skipped: Vec<Track> = self.queue.drain(..i).collect();
                if let Some(track) = self.queue.front_mut() { track.user_requested = true; }
                self.end_current(Some("skip"), true, "other_track");
                if let Some(cur) = self.current.take() {
                    self.history.push(cur);
                }
                self.history.extend(skipped);
                self.trim_history();
                self.stop_audio();
                self.paused = false;
                self.play_from_queue();
                self.refresh_wave();
                self.flush_feedback();
            }
            Cmd::Repeat(r) => {
                self.repeat = r;
                if r == Repeat::One { self.cancel_overlap(); }
            }
            Cmd::Crossfade(seconds) => {
                self.crossfade_seconds = seconds.min(24);
                self.mix_probe = None;
                if seconds == 0 { self.cancel_overlap(); }
            }
            Cmd::AdvancedAutomix => {
                self.mix_probe = None;
                self.cancel_overlap();
            }
            Cmd::Enqueue { mut track, next } => {
                track.user_requested = true;
                track.batch_id.clear();
                track.queue_index = None;
                if next {
                    self.queue.push_front(track);
                    self.prefetch = None;
                    if self.loaded {
                        self.prefetch_next();
                    }
                } else {
                    self.queue.push_back(track);
                }
            }
            Cmd::Rules(rules) => {
                let skip = self.current.as_ref().is_some_and(|t| rules.blocked_artist(t) && !self.rules.blocked_artist(t));
                self.rules = rules;
                self.filter_queue();
                if self.empty_batches >= 4 && self.list.is_none() {
                    self.empty_batches = 0;
                    self.retry_at = None;
                    self.fetch_batch();
                }
                if skip { self.advance(End::Skip); }
            }
            Cmd::Anticensor(enabled) => {
                if self.anticensor != enabled {
                    self.anticensor = enabled;
                    self.reset_replacements(false);
                }
            }
            Cmd::CatalogUpdated => {
                if self.loaded && self.overlap.is_none() {
                    self.prefetch = None;
                    self.prefetching = None;
                    self.prefetch_revision += 1;
                    self.mix_probe = None;
                }
            }
            Cmd::AllowExplicit(allow) => self.set_allow_explicit(allow),
            Cmd::Shuffle(on) => {
                self.shuffle = on;
                if self.list.is_some() {
                    self.filter_queue();
                    if !crate::api::allow_explicit() {
                        self.queue.retain(|t| !t.explicit);
                    }
                    let mut manual = VecDeque::new();
                    let mut automatic = Vec::with_capacity(self.queue.len());
                    for (i, track) in self.queue.drain(..).enumerate() {
                        if track.queue_index.is_none() || track.user_requested || track.revisiting {
                            manual.push_back((i, track));
                        } else {
                            automatic.push(track);
                        }
                    }
                    if on {
                        shuffle(&mut automatic);
                    } else {
                        automatic.sort_unstable_by_key(|t| t.queue_index);
                    }
                    let mut tracks = automatic.into_iter();
                    while let Some((at, track)) = manual.pop_front() {
                        self.queue.extend(tracks.by_ref().take(at - self.queue.len()));
                        self.queue.push_back(track);
                    }
                    self.queue.extend(tracks);
                    self.prefetch = None;
                    if self.loaded {
                        self.prefetch_next();
                    }
                }
            }
        }
    }

    fn merge_likes(&self, ids: Vec<String>) {
        if ids.is_empty() { return; }
        let mut likes = self.likes.lock().unwrap();
        let before = likes.len();
        likes.extend(ids.into_iter().filter(|id| !self.pending_likes.contains(id) && self.changed_likes.get(id) != Some(&false)));
        let changed = before != likes.len();
        drop(likes);
        if changed { self.sh().likes_revision += 1; }
    }

    fn set_liked(&self, id: &str, liked: bool) {
        let mut likes = self.likes.lock().unwrap();
        if liked { likes.insert(id.to_owned()); } else { likes.remove(id); }
        drop(likes);
        self.sh().likes_revision += 1;
    }

    fn toggle_like(&mut self, t: Track) {
        // Лайки живут в Яндексе: id SoundCloud и YouTube Music там смысла не имеют
        // (их лайкает sc_ui::sc_toggle_like).
        if t.id.starts_with("sc:") || t.id.starts_with("yt:") || t.id.starts_with("vk:") {
            return;
        }
        let Some(api) = self.api.clone() else { return };
        if !self.pending_likes.insert(t.id.clone()) { return; }
        let remove = self.likes.lock().unwrap().contains(&t.id);
        self.set_liked(&t.id, !remove);
        let (uid, full, tx) = (self.uid.clone(), t.full_id(), self.tx.clone());
        let session = self.account_generation;
        let track = t.clone();
        let _ = self.bg.send(Box::new(move || {
            let result = api.like(&uid, &full, remove);
            let _ = tx.send(Msg::LikeSaved { session, track, liked: !remove, result });
        }));
        // Лайк трека из волны оригинал сообщает и самой волне, чтобы она его учла.
        if self.session.is_empty() {
            return;
        }
        let in_wave = self
            .current
            .iter()
            .chain(self.queue.iter())
            .chain(self.history.iter())
            .find(|w| w.id == t.id && !w.batch_id.is_empty())
            .cloned();
        if let Some(w) = in_wave {
            self.feedback(if remove { "unlike" } else { "like" }, Some(&w), None);
        }
    }

    // ---------- очередь ----------

    fn start_wave(&mut self, src: Source, fetch: bool) {
        // Пропуск уходит ещё в старую волну: clear_queue отправит его туда.
        self.end_current(Some("skip"), true, "other_track");
        self.clear_queue();
        self.list = None;
        self.set_source(src);
        self.feedback("radioStarted", None, None);
        if fetch {
            self.fetch_batch_with(true);
        }
    }

    fn fetch_batch(&mut self) {
        self.fetch_batch_with(false);
    }

    fn request_wave_filters(&self, source: Source, finish: WaveFilterResult) {
        let (Some(api), Some(station)) = (self.api.clone(), source.station().map(str::to_owned)) else {
            finish(Err("Нет подключения к Яндекс Музыке".into()));
            return;
        };
        let seeds = source.explicit_seeds().map(<[String]>::to_vec);
        let queue = if self.source.private_wave() { Vec::new() } else { self.rotor_queue() };
        let gen = self.batch_gen;
        let tx = self.tx.clone();
        let _ = self.bg.send(Box::new(move || {
            let res = api.wave_session(&station, seeds, WaveSession::New, &queue, &[], false).and_then(|batch| {
                if batch.session.is_empty() { Err("Сервер не вернул сессию волны".into()) } else { Ok(batch) }
            });
            let _ = tx.send(Msg::WaveFilters { source, res, gen, finish });
        }));
    }

    fn fetch_batch_with(&mut self, replace: bool) {
        if self.fetching || self.list.is_some() || self.empty_batches >= 4 || self.retry_at.is_some() {
            return;
        }
        let Some(station) = self.source.station().map(String::from) else { return };
        let Some(api) = self.api.clone() else { return };
        self.fetching = true;
        self.retry_at = None;
        if self.played_station != station {
            self.played_station = station.clone();
            if matches!(self.source, Source::Wave) {
                self.restore_wave();
            }
        }
        let (session, queue) = if self.session.is_empty() {
            (WaveSession::New, if replace { Vec::new() } else { self.rotor_queue() })
        } else if self.clone_pending {
            (WaveSession::Clone(self.session.clone()), self.restore_last.clone().into_iter().collect())
        } else {
            (WaveSession::Next(self.session.clone()), self.rotor_queue())
        };
        let feedbacks = std::mem::take(&mut self.deferred);
        let tx = self.tx.clone();
        let gen = self.batch_gen;
        let seeds = self.source.explicit_seeds().map(<[String]>::to_vec);
        let saved_seeds = self.personal_seeds.clone();
        let incognito = self.source.private_wave();
        // В очереди фонового потока: запрос уйдёт после уже отправленных фидбеков.
        let _ = self.bg.send(Box::new(move || {
            let (session, seeds) = if seeds.is_none() && station == WAVE {
                choose_personal_session(session, saved_seeds, || api.wave_settings())
            } else {
                (session, seeds)
            };
            let res = api.wave_session(&station, seeds, session, &queue, &feedbacks, incognito);
            let _ = tx.send(Msg::Batch { res, feedbacks, replace, gen });
        }));
    }

    fn on_batch(&mut self, b: Batch, replace: bool) {
        self.batch_id = b.batch_id;
        self.clone_pending = false;
        self.restore_last = None;
        if self.source.personal_wave() {
            if let Some(seeds) = b.seeds.filter(|seeds| personal_wave_seeds(seeds)) {
                self.personal_seeds = Some(seeds);
            }
        }
        if !b.session.is_empty() {
            // Сессия могла подхватиться с прошлого запуска — radioStarted нужен и ей.
            let changed = b.session != self.session;
            self.session = b.session;
            if std::mem::take(&mut self.radio_started_pending) {
                self.feedback("radioStarted", None, None);
            }
            if changed {
                self.save_wave();
            }
        }
        self.merge_likes(b.liked);
        if replace {
            self.queue.clear();
            self.prefetch = None;
        }
        let cursor = b.tracks.last().map(Track::full_id);
        let mut queued: HashSet<String> = self.queue.iter().map(|t| t.id.clone()).collect();
        if let Some(current) = &self.current { queued.insert(current.id.clone()); }
        let before = self.queue.len();
        let now = crate::config::now_secs();
        let daily = self.rules.unique_wave && !self.source.private_wave();
        self.queue.extend(b.tracks.into_iter().filter(|t| {
            (crate::api::allow_explicit() || !t.explicit) && self.rules.allows(t, true)
                && !(daily && self.wave_history.contains(&t.id, now)) && queued.insert(t.id.clone())
        }));
        if self.queue.len() == before {
            self.filtered_cursor = cursor;
            self.empty_batches += 1;
            if self.empty_batches < 4 {
                self.retry_at = Some(Instant::now() + Duration::from_millis(450));
            } else {
                self.error("Волна пока не нашла треков с этими фильтрами");
            }
        } else {
            self.empty_batches = 0;
            self.filtered_cursor = None;
        }
        if replace {
            self.advance(End::Restart);
        } else if self.current.is_none() {
            self.play_from_queue();
        } else if self.loaded {
            self.prefetch_next();
        }
    }

    fn trim_history(&mut self) {
        if self.history.len() > 50 {
            let n = self.history.len() - 50;
            self.history.drain(..n);
        }
    }

    /// Смена трека. Фидбек «дослушал» и «пропуск» ждёт следующего запроса треков и уходит
    /// вместе с ним, как у оригинала.
    fn advance(&mut self, end: End) {
        let (kind, reason) = match end {
            End::Finished => ("trackFinished", "finish"),
            End::Skip => ("skip", "skip"),
            End::Dislike => ("dislike", "dislike"),
            End::Restart => ("skip", "other_track"),
        };
        self.end_current(Some(kind), true, reason);
        if let Some(cur) = self.current.take() {
            self.history.push(cur);
            self.trim_history();
        }
        if matches!(end, End::Skip) && self.overlap.as_ref().is_some_and(|o| o.rendered) {
            if let Some(overlap) = self.overlap.take() {
                if overlap.buffer.complete() {
                    if let Ok(decoder) = Decoder::new(overlap.buffer.reader()) {
                        self.prefetch = Some((overlap.track_id, (overlap.buffer, decoder)));
                    }
                }
            }
        }
        let overlap = if matches!(end, End::Finished | End::Skip) { self.overlap.take() } else { None };
        self.stop_audio();
        self.overlap = overlap;
        self.play_from_queue();
        if matches!(end, End::Skip | End::Dislike) {
            self.refresh_wave();
        }
    }

    /// Пропуск в волне, как у оригинала: заиграл следующий трек, остальные несыгранные треки
    /// волны убираются и сразу просятся новые, а пропуск уходит в том же запросе. Так волна
    /// подстраивается сразу, а не через пакет. Треки, добавленные вручную, остаются.
    fn refresh_wave(&mut self) {
        if self.list.is_some() || self.source.station().is_none() || self.session.is_empty() {
            return;
        }
        self.queue.retain(|t| t.batch_id.is_empty() || t.revisiting);
        if let Some((id, _)) = &self.prefetch {
            if !self.queue.iter().any(|t| t.id == *id) {
                self.prefetch = None;
            }
        }
        self.fetch_batch();
    }

    /// Список закончился: по кругу (исполнитель) или волна по нему (плейлист, альбом).
    fn list_finished(&mut self) {
        if self.rules.stop_at_end { return; }
        let Some(l) = self.list.take() else { return };
        match l.after {
            After::Loop => {
                let mut all: Vec<_> = Self::ordered(&l.all, 0..l.all.len()).collect();
                if self.shuffle {
                    shuffle(&mut all);
                }
                self.queue.extend(all);
                self.list = Some(l);
            }
            After::Wave(src) => {
                self.flush_feedback();
                self.set_source(src);
                self.session.clear();
                self.feedback("radioStarted", None, None);
            }
        }
    }

    /// Как у оригинала при смене настроек волны: текущий трек доигрывает (если он не 18+, а их
    /// выключили), а несыгранные треки волны заменяет новая сессия уже с этим флагом.
    fn set_allow_explicit(&mut self, allow: bool) {
        crate::api::ALLOW_EXPLICIT.store(allow, std::sync::atomic::Ordering::Relaxed);
        let wave = self.list.is_none() && self.source.station().is_some();
        let skip_current = !allow && self.current.as_ref().is_some_and(|t| t.explicit);
        if wave {
            self.queue.retain(|t| t.batch_id.is_empty());
        }
        self.reset_replacements(skip_current);
        if !allow {
            if self.blocked_list() {
                if skip_current {
                    self.queue.push_front(self.current.as_ref().unwrap().clone());
                }
                self.defer_explicit();
            } else {
                self.queue.retain(|t| !t.explicit);
            }
        }
        self.prefetch = None;
        if skip_current {
            self.end_current(Some("skip"), true, "skip");
            if let Some(cur) = self.current.take() {
                self.history.push(cur);
                self.trim_history();
            }
            self.stop_audio();
        }
        if wave {
            self.flush_feedback();
            self.session.clear();
            self.fetching = false;
            self.batch_gen += 1;
        }
        if skip_current {
            self.play_from_queue();
        }
        if wave {
            self.fetch_batch();
        }
    }

    fn reset_replacements(&mut self, skip_current: bool) {
        self.cancel_overlap();
        self.mix_probe = None;
        self.prefetch = None;
        self.prefetching = None;
        self.prefetch_revision += 1;
        self.prefetch_failure = None;
        if skip_current { return; }
        if !self.loaded && self.current.is_some() {
            self.gen += 1;
            self.download_current(None);
        } else if !(self.anticensor && crate::api::allow_explicit()) && self.current_buf.as_ref().is_some_and(|buf| buf.replacement) {
            self.restart_original(self.pos());
        }
    }

    fn blocked_list(&self) -> bool {
        !crate::api::allow_explicit()
            && self.list.as_ref().is_some_and(|list| !list.all.is_empty() && list.all.iter().all(|t| t.explicit))
    }

    fn defer_explicit(&mut self) {
        if let Some(list) = &mut self.list {
            self.queue.retain(|track| {
                if track.explicit { list.deferred.push_back(track.clone()); }
                !track.explicit
            });
        }
    }

    fn resume(&mut self) {
        if self.current.is_none() && self.empty_batches >= 4 { self.empty_batches = 0; }
        if self.paused && self.current.is_none() && self.queue.is_empty() && self.rules.stop_at_end {
            if let Some(list) = &self.list {
                if list.deferred.is_empty() { self.queue.extend(Self::ordered(&list.all, 0..list.all.len())); }
            }
        }
        self.paused = false;
        if self.retry_current && self.current.is_some() {
            self.errors_in_row = 0;
            self.start_current();
            return;
        }
        if let Some(pos) = self.held_pos.filter(|_| self.loaded && self.audio.is_none()) {
            if !self.restore_at(pos) {
                self.paused = true;
                self.error("Не найдено аудиоустройство");
                return;
            }
        }
        let loaded = self.loaded;
        if let Some(l) = self.listen.as_mut().filter(|_| loaded) {
            l.go();
        }
        if self.current.is_none() {
            if self.list.is_some() || !self.queue.is_empty() {
                self.play_from_queue();
                return;
            }
            if self.sh().status == Status::Ready { self.fetch_batch(); }
        }
        if let Some(overlap) = &self.overlap {
            overlap.sink.pause();
        }
        if loaded {
            if let Some(sink) = self.sink() { sink.play(); }
            if let Some(overlap) = &self.overlap { overlap.sink.play(); }
        }
        self.record_wave_play();
    }

    fn record_wave_play(&mut self) {
        if self.recorded_current || !self.loaded || self.paused || self.list.is_some() || self.source.private_wave() { return; }
        if let Some(track) = self.current.as_ref().filter(|t| !t.user_requested) {
            self.recorded_current = true;
            if let Err(error) = self.wave_history.record(&track.id, crate::config::now_secs()) {
                self.error(format!("Не удалось сохранить историю Волны: {error}"));
            }
        }
    }

    fn ordered(tracks: &[Track], range: std::ops::Range<usize>) -> impl Iterator<Item = Track> + '_ {
        range.map(|index| {
            let mut t = tracks[index].clone();
            t.queue_index = Some(index);
            t
        })
    }

    fn filter_queue(&mut self) {
        let wave = self.list.is_none() && self.source.station().is_some();
        let daily = wave && self.rules.unique_wave && !self.source.private_wave();
        let now = crate::config::now_secs();
        self.queue.retain(|t| self.rules.allows(t, wave)
            && (t.user_requested || t.revisiting || !daily || !self.wave_history.contains(&t.id, now)));
        if self.prefetch.as_ref().is_some_and(|(id, _)| self.queue.front().is_none_or(|t| &t.id != id)) {
            self.prefetch = None;
        }
    }

    fn play_from_queue(&mut self) {
        self.filter_queue();
        let blocked_list = self.blocked_list();
        if blocked_list {
            self.defer_explicit();
        } else if crate::api::allow_explicit() {
            if let Some(list) = &mut self.list { self.queue.append(&mut list.deferred); }
        } else {
            self.queue.retain(|t| !t.explicit);
        }
        if self.queue.is_empty() && self.list.is_some() && !blocked_list {
            match (&self.list, self.repeat) {
                (Some(l), Repeat::All) => {
                    self.queue.extend(Self::ordered(&l.all, 0..l.all.len()));
                }
                _ => self.list_finished(),
            }
        }
        if !crate::api::allow_explicit() {
            self.queue.retain(|t| !t.explicit);
        }
        self.filter_queue();
        match self.queue.pop_front() {
            Some(t) => {
                if t.user_requested && t.batch_id.is_empty() && self.rules.stop_at_end && self.list.is_none() {
                    let after = After::Wave(self.source.clone());
                    self.queue.retain(|next| next.user_requested);
                    self.list = Some(ListPlay {
                        all: std::iter::once(t.clone()).chain(self.queue.iter().cloned()).collect(),
                        deferred: VecDeque::new(),
                        after,
                    });
                    self.batch_gen += 1;
                    self.fetching = false;
                    self.retry_at = None;
                    self.flush_feedback();
                    self.session.clear();
                    self.set_source(Source::List { kind: ListKind::Tracks, id: "queue".into(), title: "Очередь".into() });
                }
                self.current = Some(t);
                self.start_current();
            }
            None => {
                self.current = None;
                self.current_buf = None;
                if self.list.is_some() { self.paused = true; }
                self.gen += 1;
                let mut s = self.sh();
                s.track = None;
                s.loading = self.empty_batches < 4 && self.list.is_none() && self.source.station().is_some();
                drop(s);
                if self.empty_batches >= 4 { self.paused = true; }
            }
        }
        // Как у оригинала: новый пакет волны нужен, когда заиграл последний трек очереди.
        if self.queue.is_empty() {
            self.fetch_batch();
        }
    }

    fn prev(&mut self) {
        if self.loaded && self.pos() > 4.0 {
            self.resume_from_buf(0.0);
            return;
        }
        if !crate::api::allow_explicit() {
            self.history.retain(|t| !t.explicit);
        }
        if let Some(p) = self.history.pop() {
            self.end_current(Some("skip"), false, "back_skip");
            if let Some(mut c) = self.current.take() {
                c.revisiting = true;
                self.queue.push_front(c);
            }
            self.stop_audio();
            self.current = Some(p);
            self.start_current();
        } else if self.loaded {
            self.resume_from_buf(0.0);
        }
    }

    // ---------- загрузка ----------

    /// Длительность для таймеров: у треков YouTube из поиска/подборок `duration_ms` бывает 0 —
    /// берём её из уже загруженных метаданных потока и запоминаем в текущем треке и очереди.
    /// Подставить настоящего автора YouTube из уже полученных метаданных (в истории/лайках
    /// и старых списках бывает заглушка «YouTube Music» без ссылки на артиста).
    fn apply_known_meta(&mut self, t: &mut Track) {
        if !t.id.starts_with("yt:") {
            return;
        }
        let Some((cid, artist)) = crate::yt::cached_artist(&t.id) else { return };
        if artist.is_empty() || artist == "YouTube Music" || artist == "YouTube" {
            return;
        }
        if t.artists == artist && !t.artist_list.is_empty() {
            return;
        }
        t.artists = artist.clone();
        t.artist_list = vec![crate::api::Named { id: cid.clone(), name: artist.clone() }];
        if let Some(cur) = &mut self.current {
            if cur.id == t.id {
                cur.artists = artist.clone();
                cur.artist_list = t.artist_list.clone();
            }
        }
        for q in self.queue.iter_mut() {
            if q.id == t.id && (q.artists != artist || q.artist_list.is_empty()) {
                q.artists = artist.clone();
                q.artist_list = t.artist_list.clone();
            }
        }
        crate::sc::fix_metadata(&t.id, &artist, &cid);
        self.sh().track = Some(t.clone());
    }

    fn apply_known_duration(&mut self, t: &mut Track) -> u64 {
        self.apply_known_meta(t);
        if t.duration_ms == 0 && t.id.starts_with("yt:") {
            let d = crate::yt::cached_duration_ms(&t.id);
            if d > 0 {
                t.duration_ms = d;
                if let Some(cur) = &mut self.current {
                    cur.duration_ms = d;
                }
                for q in self.queue.iter_mut() {
                    if q.id == t.id && q.duration_ms == 0 {
                        q.duration_ms = d;
                    }
                }
                crate::sc::fix_duration(&t.id, d);
            }
        }
        t.duration_ms
    }

    fn start_current(&mut self) {
        self.retry_current = false;
        self.song_cue = 0.0; self.song_tempo = None;
        self.recorded_current = false;
        self.gen += 1;
        self.loaded = false;
        self.listen = None;
        self.current_buf = None;
        let Some(mut t) = self.current.clone() else { return };
        let known_ms = self.apply_known_duration(&mut t);
        // Как у оригинала, трек начат сразу, а не когда докачался: иначе пропуск до загрузки
        // не доходит до волны, и она отдаёт этот трек снова.
        self.begin_listen(&t, false);
        self.feedback("trackStarted", Some(&t), None);
        {
            let mut s = self.sh();
            s.audio = Default::default();
            s.track = Some(t.clone());
            s.position = 0.0;
            s.duration = known_ms as f32 / 1000.0;
            s.loading = true;
        }
        if let Some(overlap) = self.overlap.take() {
            if overlap.track_id == t.id {
                if let Some((_, _, sink)) = &mut self.audio {
                    *sink = overlap.sink;
                    self.song_cue = overlap.cue;
                    self.song_tempo = overlap.tempo;
                    self.fade = overlap.control;
                    self.fade.reset();
                    self.media_seconds = overlap.media_seconds;
                    let replacement = overlap.buffer.replacement;
                    let audio = Arc::downgrade(&overlap.buffer);
                    self.current_buf = Some(overlap.buffer);
                    self.loaded = true;
                    self.errors_in_row = 0;
                    {
                        let mut state = self.sh();
                        state.audio = audio;
                        state.loading = false;
                        // Раньше длительность тут обновлялась только для подмены: при автопереходе
                        // с кроссфейдом у следующего трека с неизвестной длительностью таймеры
                        // застревали на 00:00.
                        if (replacement || t.duration_ms == 0) && self.media_seconds > 0.0 {
                            state.duration = self.media_seconds;
                        } else if t.duration_ms > 0 {
                            state.duration = t.duration_ms as f32 / 1000.0;
                        } else {
                            state.duration = self.media_seconds;
                        }
                    }
                    let elapsed = self.sink().map_or(0.0, |sink| sink.get_pos().as_secs_f32());
                    if let Some(listen) = &mut self.listen {
                        listen.played = f64::from(elapsed);
                        if !self.paused { listen.go(); }
                    }
                    self.record_wave_play();
                    self.remember_wave(&t);
                    return;
                }
            }
        }
        if self.prefetch.as_ref().map(|(id, _)| *id == t.id).unwrap_or(false) {
            let (_, b) = self.prefetch.take().unwrap();
            self.play_loaded(b);
            return;
        }
        if self.prefetching.as_deref() == Some(t.id.as_str()) {
            return;
        }
        self.download_current(None);
    }

    fn restart_original(&mut self, position: f32) {
        self.stop_audio();
        if let Some(listen) = &mut self.listen { listen.stop(); }
        self.current_buf = None;
        self.gen += 1;
        self.sh().loading = true;
        self.download_current(Some(position));
    }

    fn download_current(&self, resume: Option<f32>) {
        let Some(t) = self.current.clone() else { return };
        let gen = self.gen;
        let enabled = self.anticensor;
        let tx = self.tx.clone();
        let api = self.api.clone();
        thread::spawn(move || {
            let mut cue = 0.0;
            // Внешние сервисы (sc:/yt:/vk:) качают поток сами и Яндекс-API не требуют;
            // для них resume — обычная загрузка с последующим seek.
            let external = t.id.starts_with("sc:") || t.id.starts_with("yt:") || t.id.starts_with("vk:");
            if resume.is_none() {
                let res = load_track(api.as_ref(), &t, enabled, Duration::from_secs(2));
                let _ = tx.send(Msg::Audio { gen, res, cue, resume });
                return;
            }
            let pos = resume.unwrap_or(0.0);
            let loaded = if external {
                load_track(api.as_ref(), &t, enabled, Duration::from_secs(2))
            } else {
                match api.as_ref() {
                    Some(api) => load_original(api, &t),
                    None => Err("Нужен вход в Яндекс Музыку".to_string()),
                }
            };
            let res = loaded.and_then(|(buf, mut decoder)| {
                if pos > 0.0 {
                    let end = decoder.total_duration().map_or(pos, |d| (d.as_secs_f32() - 0.05).max(0.0));
                    cue = pos.min(end);
                    if decoder.try_seek(Duration::from_secs_f32(cue)).is_err() {
                        cue = 0.0;
                        decoder = Decoder::new(buf.reader()).map_err(|e| e.to_string())?;
                    }
                }
                Ok((buf, decoder))
            });
            let _ = tx.send(Msg::Audio { gen, res, cue, resume });
        });
    }

    /// Убрать наложение кроссфейда, не трогая основной поток (для stop_audio/clear_queue).
    fn drop_overlap(&mut self) {
        self.fade.reset();
        self.shared.lock().unwrap().mix_transition.clear();
        let Some(overlap) = self.overlap.take() else { return };
        drop(overlap.sink);
        if self.queue.front().is_some_and(|t| t.id == overlap.track_id) && overlap.buffer.complete() {
            if let Ok(decoder) = Decoder::new(overlap.buffer.reader()) {
                self.prefetch = Some((overlap.track_id, (overlap.buffer, decoder)));
            }
        }
    }

    fn cancel_overlap(&mut self) {
        self.fade.reset();
        self.shared.lock().unwrap().mix_transition.clear();
        let position = self.pos();
        let Some(overlap) = self.overlap.take() else { return };
        drop(overlap.sink);
        if overlap.outgoing.is_some() {
            self.fresh_sink();
            if !self.restore_at(position) {
                self.audio = None;
                self.held_pos = Some(position);
                self.paused = true;
                self.error("Не удалось продолжить текущий трек");
            }
        }
        if let Some(sink) = self.sink() { sink.set_volume(self.volume * self.volume); }
        if self.queue.front().is_some_and(|t| t.id == overlap.track_id) && overlap.buffer.complete() {
            if let Ok(decoder) = Decoder::new(overlap.buffer.reader()) {
                self.prefetch = Some((overlap.track_id, (overlap.buffer, decoder)));
            }
        }
    }

    fn begin_overlap(&mut self) {
        let (Some(current), Some(next), Some((id, (buf, decoder)))) = (&self.current, self.queue.front(), &self.prefetch) else { return };
        if next.id != *id || !self.can_prefetch(next) { return; }
        let duration = if self.media_seconds > 0.0 { self.media_seconds } else { current.duration_ms as f32 / 1000.0 };
        let next_duration = decoder.total_duration().map(|d| d.as_secs_f32()).unwrap_or(next.duration_ms as f32 / 1000.0);
        let pos = self.pos();
        if duration <= 0.0 || next_duration <= 0.0 || duration - pos > if crate::crossfade::models::ready() { (duration*0.40).max(105.0) } else { crate::crossfade::analysis::EDGE_SECONDS + 12.0 } || !buf.complete() { return; }
        if !self.shuffle && matches!(self.source, Source::List { kind: ListKind::Album, .. })
            && self.list.as_ref().is_some_and(|list| list.all.windows(2).any(|pair| pair[0].id == current.id && pair[1].id == next.id)) {
            return;
        }
        let matching = self.mix_probe.as_ref().is_some_and(|p| p.gen == self.gen && p.next == *id && p.seconds == self.crossfade_seconds && p.advanced == crate::crossfade::models::ready());
        if !matching && self.mix_probe.as_ref().is_none_or(|p| p.pending.is_none()) {
            if let Some(current_buf) = self.current_buf.as_ref().filter(|b| b.complete()) {
                self.mix_probe = Some(MixProbe::start(self.gen, id.clone(), self.crossfade_seconds,
                    current_buf.clone(), buf.clone(), MixContext { duration, next_duration, position: pos }));
            }
        }
        let probe = self.mix_probe.as_ref().filter(|p| p.gen == self.gen && p.next == *id && p.seconds == self.crossfade_seconds && p.advanced == crate::crossfade::models::ready());
        let mut plan = probe.and_then(|p| p.prepared.as_ref().map(|ready| ready.plan))
            .unwrap_or_else(|| crate::crossfade::Plan::basic(self.crossfade_seconds, duration, next_duration));
        let rendered = probe.and_then(|p| p.prepared.as_ref()).is_some_and(|p| p.style.is_some());
        if rendered && pos>=plan.start && plan.fade_ms(pos).is_none() {
            self.mix_probe = None;
            return;
        }
        if !rendered && probe.is_some_and(|p| p.prepared.is_some()) { plan.catch_up(pos); }
        if pos < plan.start {
            self.next_tick = Duration::from_secs_f32((plan.start - pos).clamp(0.004, 0.2));
            return;
        }
        if probe.is_some_and(|p| p.pending.is_some() && p.started.elapsed() < Duration::from_secs(2)) && plan.end - pos > 0.45 {
            self.next_tick = Duration::from_millis(15);
            return;
        }
        let Some(ms) = plan.fade_ms(pos) else { return };
        let Some((_, handle, _)) = &self.audio else { return };
        let Ok(sink) = Sink::try_new(handle) else { return };
        let Some((track_id, (buffer, decoder))) = self.prefetch.take() else { return };
        let prepared = self.mix_probe.take().filter(|p| p.gen == self.gen && p.next == track_id && p.seconds == self.crossfade_seconds && p.advanced == crate::crossfade::models::ready()).and_then(|probe| probe.prepared);
        let style = prepared.as_ref().and_then(|p| p.style);
        let mut decoder = prepared.and_then(|mix| mix.intro).unwrap_or(decoder);
        let mut outgoing = None;
        if rendered {
            let skip = plan.elapsed(pos);
            outgoing = plan.outgoing_tempo.map(|tempo| (plan.start,tempo,skip));
            if skip > 0.0 && !decoder.skip_intro(skip) {
                self.prefetch = Decoder::new(buffer.reader()).ok().map(|d| (track_id, (buffer,d)));
                return;
            }
            plan.cue += plan.tempo.map_or(skip, |tempo| tempo.media_time(skip));
            plan.tempo = plan.tempo.and_then(|tempo| tempo.after(skip));
        }
        let lead_ms = ((plan.lead_in * 1000.0).round() as i32).min(ms - 100).max(0) as u16;
        let fade_ms = ms - i32::from(lead_ms);
        let control = crate::crossfade::Control::default();
        if !rendered { control.start(fade_ms, lead_ms, plan.mix); }
        let source = Eq::new(decoder, self.eq.clone(), control.clone());
        sink.set_volume(self.volume * self.volume);
        if rendered {
            if let Some(old) = self.sink() { old.set_volume(0.0); }
        } else { self.fade.start(-fade_ms, lead_ms, plan.mix); }
        if let Some(style) = style { self.shared.lock().unwrap().mix_transition = style.title().into(); }
        sink.append(source);
        self.overlap = Some(Overlap { track_id, sink, control, tempo: plan.tempo, outgoing, cue: plan.cue, buffer, media_seconds: next_duration, rendered, duration: Duration::from_millis(ms as u64) });
    }

    fn can_prefetch(&self, next: &Track) -> bool {
        !self.paused && (crate::api::allow_explicit() || !next.explicit)
            && self.rules.allows(next, self.list.is_none())
            && !self.prefetch_failure.as_ref().is_some_and(|(id, at, n)| {
                *id == next.id && (*n >= 3 || Instant::now() < *at)
            })
    }

    fn prefetch_next(&mut self) {
        if self.overlap.is_some() || self.paused { return; }
        // Следующий трек качаем под конец текущего: не держать в памяти два файла всё время.
        let near_end = {
            let s = self.shared.lock().unwrap();
            s.duration > 0.0 && s.duration - s.position <= if self.crossfade_seconds > 0 && crate::crossfade::models::ready() { (s.duration*0.45).max(120.0) } else if self.crossfade_seconds > 0 { 60.0 } else { 45.0 }
        };
        if !near_end {
            return;
        }
        let Some(next) = self.queue.front().filter(|t| self.can_prefetch(t)).cloned() else { return };
        let have = self.prefetch.as_ref().map(|(id, _)| *id == next.id).unwrap_or(false);
        if have || self.prefetching.is_some() {
            return;
        }
        let api = self.api.clone();
        self.prefetching = Some(next.id.clone());
        let enabled = self.anticensor;
        let revision = self.prefetch_revision;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let res = load_track(api.as_ref(), &next, enabled, Duration::from_secs(4));
            let _ = tx.send(Msg::Prefetch { id: next.id, revision, res });
        });
    }

    fn play_loaded(&mut self, (buf, src): Audio) {
        if buf.replacement && !(self.anticensor && crate::api::allow_explicit()) {
            self.restart_original(0.0);
            return;
        }
        self.media_seconds = src.total_duration().map(|d| d.as_secs_f32()).unwrap_or_default();
        let Some(mut t) = self.current.clone() else { return };
        // У треков из поиска YouTube длительность в списке неизвестна (0) — берём её из
        // уже полученных метаданных yt-dlp, иначе полоса и таймеры застревают на 00:00.
        self.apply_known_duration(&mut t);
        if !self.ensure_audio() {
            self.error("Не найдено аудиоустройство");
            self.paused = true;
            self.retry_current = true;
            self.sh().loading = false;
            return;
        }
        let vol = self.volume * self.volume;
        let paused = self.paused;
        // fresh_sink заводит новое управление фейдом (короткий фейд-ин), поэтому Eq — после него.
        self.fresh_sink();
        let src = Eq::new(src, self.eq.clone(), self.fade.clone());
        if let Some(sink) = self.sink() {
            sink.set_volume(vol);
            sink.append(src);
            if paused {
                sink.pause()
            } else {
                sink.play()
            }
        }
        let replacement = buf.replacement;
        let audio = Arc::downgrade(&buf);
        self.current_buf = Some(buf);
        self.loaded = true;
        self.held_pos = None;
        self.resume_pending = false;
        self.errors_in_row = 0;
        {
            let mut state = self.sh();
            state.audio = audio;
            state.loading = false;
            state.duration = if (replacement || t.duration_ms == 0) && self.media_seconds > 0.0 {
                self.media_seconds
            } else if t.duration_ms > 0 {
                t.duration_ms as f32 / 1000.0
            } else {
                self.media_seconds
            };
        }
        if let Some(l) = self.listen.as_mut().filter(|_| !paused) {
            l.go();
        }
        self.record_wave_play();
        self.remember_wave(&t);
        self.prefetch_next();
    }

    // ---------- память волны ----------

    fn remember_wave(&mut self, t: &Track) {
        if self.source.station() == Some(self.played_station.as_str()) && !t.batch_id.is_empty() {
            self.save_wave_with(Some(t.full_id()));
        }
    }

    /// «Моя волна» после перезапуска продолжается, как у оригинала: сервер клонирует прошлую
    /// сессию вместе с её историей. Иначе волна начинает с чистого листа.
    fn restore_wave(&mut self) {
        let first = !std::mem::replace(&mut self.wave_restored, true);
        let Some(w) = load_wave_state() else { return };
        if w.uid != self.uid {
            return;
        }
        if first {
            self.personal_seeds = w.seeds;
        }
        // Сессию берём только при запуске; если сервер её уже закрыл, wave_session начнёт новую.
        let fresh = crate::config::now_secs().saturating_sub(w.at) < WAVE_SESSION_TTL;
        if first && fresh && self.session.is_empty() && !w.session.is_empty() {
            self.session = w.session;
            self.clone_pending = true;
            self.restore_last = Some(w.last).filter(|l| !l.is_empty());
        }
    }

    fn save_wave(&self) {
        let last = self.current.as_ref().filter(|t| !t.batch_id.is_empty()).map(|t| t.full_id());
        self.save_wave_with(last);
    }

    fn save_wave_with(&self, last: Option<String>) {
        if !self.source.personal_wave() || self.uid.is_empty() {
            return;
        }
        let w = serde_json::json!({
            "uid": self.uid,
            "session": self.session,
            "last": last.unwrap_or_default(),
            "at": crate::config::now_secs(),
            "seeds": self.personal_seeds,
        });
        let path = crate::config::dir().join("wave.json");
        let tmp = path.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, w.to_string()).and_then(|_| std::fs::rename(&tmp, &path)) {
            let _ = std::fs::remove_file(&tmp);
            log(format!("wave.json: {e}"));
        }
    }

    fn on_load_error(&mut self, e: String) {
        self.errors_in_row += 1;
        let name = self.current.as_ref().map(|t| t.title.clone()).unwrap_or_default();
        self.error(format!("«{name}» не загрузился: {e}"));
        self.listen = None;
        if self.errors_in_row < 5 {
            self.current = None;
            self.stop_audio();
            self.play_from_queue();
        } else {
            self.paused = true;
            self.retry_current = true;
            self.sh().loading = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn restored_wave_uses_the_latest_remote_settings_and_falls_back_to_saved_seeds() {
        let saved = vec![WAVE.into(), "settingLanguage:russian".into()];
        let remote = vec![WAVE.into(), "settingMoodEnergy:calm".into()];
        let (session, chosen) = choose_personal_session(
            WaveSession::Clone("old".into()), Some(saved.clone()), || Some(remote.clone()),
        );
        assert!(matches!(session, WaveSession::New));
        assert_eq!(chosen, Some(remote));
        let (session, chosen) = choose_personal_session(
            WaveSession::Clone("old".into()), Some(saved.clone()), || None,
        );
        assert!(matches!(session, WaveSession::Clone(id) if id == "old"));
        assert_eq!(chosen, Some(saved));
    }

    #[test]
    fn failed_wave_request_keeps_the_session_and_retries_feedback_in_order() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        engine.session = "same-session".into();
        engine.fetching = true;
        let older = serde_json::json!({"event":{"type":"trackFinished","trackId":"1"}});
        let newer = serde_json::json!({"event":{"type":"skip","trackId":"2"}});
        engine.deferred.push(newer.clone());
        engine.handle(Msg::Batch {
            res: Err("temporary connection failure".into()), feedbacks: vec![older.clone()],
            replace: false, gen: engine.batch_gen,
        });
        assert_eq!(engine.session, "same-session");
        assert_eq!(engine.deferred, vec![older, newer]);
        assert!(!engine.fetching && engine.retry_at.is_some());
    }

    #[test]
    fn rejected_filter_update_keeps_the_current_wave() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        let track = crate::api::parse_track(&serde_json::json!({"id": 1, "title":"fixture"})).unwrap();
        engine.current = Some(track);
        engine.session = "playing".into();
        let (tx, rx) = mpsc::channel();
        engine.handle(Msg::WaveFilters {
            source: Source::Wheel { seeds: vec!["activity:road-trip".into()], title: "В дороге".into() },
            res: Err("offline".into()),
            gen: engine.batch_gen,
            finish: Box::new(move |result| tx.send(result).unwrap()),
        });
        assert!(matches!(rx.recv().unwrap(), Err(error) if error == "offline"));
        assert_eq!(engine.session, "playing");
        assert!(matches!(engine.source, Source::Wave));
        assert_eq!(engine.current.as_ref().map(|track| track.id.as_str()), Some("1"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "uses the music catalog and the configured playback account"]
    fn audition_catalog_transition() {
        use crate::crossfade::analysis::{Edge, EDGE_SECONDS};
        let Ok(selection) = std::env::var("MUSIC_MIX_TRACKS") else { return };
        let items: Vec<&str> = selection.split('|').collect();
        assert_eq!(items.len(), 4);
        let seconds = std::env::var("MUSIC_MIX_SECONDS").ok().and_then(|value| value.parse::<u8>().ok()).unwrap_or(9).clamp(3, 24);
        let advanced = std::env::var_os("MUSIC_ADVANCED_MIX").is_some();
        if advanced {
            crate::crossfade::models::set_enabled(true);
            let deadline = Instant::now()+Duration::from_secs(180);
            while !crate::crossfade::models::ready() && Instant::now()<deadline { thread::sleep(Duration::from_millis(50)); }
            assert!(crate::crossfade::models::ready(), "{}", crate::crossfade::models::status());
        }
        let mut cfg = crate::config::Config::load_settings();
        cfg.resolve_login();
        let api = Api::new(cfg.token.as_deref().unwrap_or_default());
        let track = |artist: &str, title: &str| {
            let found = api.search(&format!("{artist} {title}"), "track").expect("catalog search failed");
            let t = found.tracks.into_iter().find(|t| t.title.eq_ignore_ascii_case(title)
                && t.artist_list.iter().any(|a| a.name.eq_ignore_ascii_case(artist))).expect("exact track missing");
            let (buf, decoder) = load_track(Some(&api), &t, true, Duration::from_secs(2)).expect("playback unavailable");
            let duration = decoder.total_duration().map(|d| d.as_secs_f32()).unwrap_or(t.duration_ms as f32 / 1000.0);
            let deadline = Instant::now() + Duration::from_secs(45);
            while !buf.complete() {
                assert!(Instant::now() < deadline, "buffer did not finish");
                thread::sleep(Duration::from_millis(50));
            }
            println!("{} — {} ({:.2} s)", t.artists, t.title, duration);
            (buf, duration)
        };
        let (out, duration) = track(items[0], items[1]);
        let (next, next_duration) = track(items[2], items[3]);
        for (buffer, at) in [(&out, (duration-EDGE_SECONDS).max(0.0)), (&next,0.0)] {
            let mut d = Decoder::new(buffer.reader()).unwrap();
            if at > 0.0 { d.try_seek(Duration::from_secs_f32(at)).unwrap(); }
            let (rate, ch) = (d.sample_rate(), d.channels());
            let edge = Edge::read(d, rate, ch, at).unwrap();
            println!("edge at {at:.2} s, BPM {:?}, RMS/bass/mid/high per second {:.2?}", edge.measured_bpm(), edge.levels());
        }
        let probe = MixProbe::start(1, "next".into(), seconds, out.clone(), next.clone(), MixContext { duration, next_duration, position: 0.0 });
        let ready = probe.pending.unwrap().recv_timeout(Duration::from_secs(150)).unwrap().expect("no adaptive mix");
        println!("analysis took {:?}", probe.started.elapsed());
        if advanced { assert!(ready.style.is_some(), "advanced planner fell back to ordinary mode"); }
        let style = ready.style;
        let plan = ready.plan;
        if let Ok(value) = std::env::var("MUSIC_MIX_MIN_SECONDS") {
            let minimum: f32 = value.parse().unwrap();
            assert!(plan.end-plan.start >= minimum,"transition too short: {}",plan.end-plan.start);
        }
        if let Ok(expected) = std::env::var("MUSIC_MIX_EXPECT_STYLE") {
            assert_eq!(style.map(|value| format!("{value:?}")),Some(expected));
        }
        println!("style {style:?}, outgoing tempo {:?}",plan.outgoing_tempo);
        println!("start {:.3}, end {:.3}, cue {:.3}, tempo {:?}, mix {:?}", plan.start, plan.end, plan.cue, plan.tempo, plan.mix);
        let mut from = Decoder::new(out.reader()).unwrap();
        from.try_seek(Duration::from_secs_f32(plan.start)).unwrap();
        let to = ready.intro.unwrap_or_else(|| Decoder::new(next.reader()).unwrap());
        let left = crate::crossfade::Control::default();
        let right = crate::crossfade::Control::default();
        let hold = (plan.lead_in * 1000.0) as u16;
        let ms = ((plan.end-plan.start)*1000.0).round() as i32 - i32::from(hold);
        if style.is_some() { left.start(-1,0,Default::default()); }
        else {
            left.start(-ms,hold,plan.mix);
            right.start(ms,hold,plan.mix);
        }
        let mut sources: Box<dyn rodio::Source<Item=f32>> = if style.is_some() {
            Box::new(Eq::new(to, Default::default(), right))
        } else { Box::new(Eq::new(from, Default::default(), left).mix(Eq::new(to, Default::default(), right))) };
        let rate = sources.sample_rate();
        let channels = sources.channels();
        let count = ((plan.end-plan.start) * rate as f32).round() as usize * usize::from(channels);
        let tail = if std::env::var_os("MUSIC_MIX_TAIL").is_some() { plan.tempo.map_or(2.0,|tempo| (tempo.hold+tempo.release-(plan.end-plan.start)).max(0.0)+4.0) } else { 0.0 };
        let rendered = count+(tail*rate as f32).round() as usize*usize::from(channels);
        let mut preview = std::env::var_os("MUSIC_MIX_PREVIEW").map(|path| {
            use std::io::Write;
            let mut file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
            let bytes = u32::try_from(rendered*2).unwrap();
            file.write_all(b"RIFF").unwrap();
            file.write_all(&(36+bytes).to_le_bytes()).unwrap();
            file.write_all(b"WAVEfmt \x10\x00\x00\x00\x01\x00").unwrap();
            file.write_all(&channels.to_le_bytes()).unwrap();
            file.write_all(&rate.to_le_bytes()).unwrap();
            file.write_all(&(rate*u32::from(channels)*2).to_le_bytes()).unwrap();
            file.write_all(&(channels*2).to_le_bytes()).unwrap();
            file.write_all(b"\x10\x00data").unwrap();
            file.write_all(&bytes.to_le_bytes()).unwrap();
            file
        });
        let mut peak = 0.0_f32;
        let mut sum = 0.0;
        let mut clipped = 0;
        for _ in 0..rendered {
            let sample = sources.next().unwrap();
            assert!(sample.is_finite());
            if let Some(file) = &mut preview {
                use std::io::Write;
                file.write_all(&((sample.clamp(-1.0,1.0)*32767.0).round() as i16).to_le_bytes()).unwrap();
            }
            peak = peak.max(sample.abs());
            if sample.abs() >= 1.0 { clipped += 1; }
            sum += f64::from(sample).powi(2);
        }
        println!("rendered {rendered} samples, peak {peak:.4}, RMS {:.3}, full-scale samples {clipped}", (sum / rendered as f64).sqrt());
        assert!(peak > 0.01 && peak <= 1.00001, "mixed peak {peak}");
        assert_eq!(clipped, 0, "mixed audio clips");
        if let Some(mut file) = preview {
            use std::io::Write;
            file.flush().unwrap();
        }

        let prepared = if advanced {
            Some(crate::crossfade::advanced::prepare(&out,&next,duration,next_duration,0.0,seconds,|| true).unwrap())
        } else { None };
        let late = std::env::var("MUSIC_MIX_LATE_SECONDS").ok().and_then(|value| value.parse::<f32>().ok());
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        engine.volume = 0.0;
        engine.paused = false;
        engine.source = Source::List { kind: ListKind::Tracks, id: String::new(), title: String::new() };
        let metadata = |id, seconds: f32| crate::api::parse_track(&serde_json::json!({
            "id": id, "title": "Test", "durationMs": (seconds * 1000.0) as u64
        })).unwrap();
        engine.current = Some(metadata(1,duration));
        engine.queue.push_back(metadata(2,next_duration));
        engine.start_current();
        engine.play_loaded((out.clone(), Decoder::new(out.reader()).unwrap()));
        engine.prefetch = Some(("2".into(), (next.clone(), Decoder::new(next.reader()).unwrap())));
        engine.cmd(Cmd::Crossfade(seconds));
        engine.cmd(Cmd::Seek((plan.start + late.unwrap_or(-1.6)).max(0.0)));
        if let Some(mix) = prepared {
            engine.mix_probe = Some(MixProbe { gen: engine.gen, next: "2".into(), seconds, advanced: true, _life: Arc::new(()),
                started: Instant::now(), pending: None,
                prepared: Some(PreparedMix { plan: mix.plan, intro: Some(mix.intro), style: Some(mix.style) }) });
        }
        let deadline = Instant::now() + Duration::from_secs_f32(plan.end-plan.start+8.0);
        let mut observed = false;
        while engine.current.as_ref().is_some_and(|t| t.id == "1") {
            assert!(Instant::now() < deadline, "audio device handoff timed out");
            engine.tick();
            if let Some(active) = &engine.overlap {
                if advanced && !observed {
                    assert!(active.rendered);
                    engine.cmd(Cmd::PlayPause);
                    assert!(engine.sink().unwrap().is_paused() && engine.overlap.as_ref().unwrap().sink.is_paused());
                    let paused = engine.pos();
                    thread::sleep(Duration::from_millis(30));
                    assert!((engine.pos()-paused).abs()<0.05);
                    engine.cmd(Cmd::Volume(0.3));
                    assert_eq!(engine.sink().unwrap().volume(),0.0);
                    assert!((engine.overlap.as_ref().unwrap().sink.volume()-0.09).abs()<0.00001);
                    engine.cmd(Cmd::Volume(0.0));
                    engine.resume();
                }
                observed = true;
                let active = engine.overlap.as_ref().unwrap();
                let expected_cue = plan.cue+late.map_or(0.0,|media| {
                    let skip = plan.elapsed(plan.start+media);
                    plan.tempo.map_or(skip,|tempo| tempo.media_time(skip))
                });
                assert!((active.cue - expected_cue).abs() < 0.08,
                    "unexpected fallback on device: actual cue {}, expected {}, position {}, target {}, probe {:?}",
                    active.cue, plan.cue, engine.pos(), plan.start,
                    engine.mix_probe.as_ref().map(|p| (p.started.elapsed(), p.pending.is_some(), p.prepared.as_ref().map(|m| m.plan.cue))));
                assert_eq!(active.tempo.is_some(), plan.tempo.is_some());
                if std::env::var_os("MUSIC_MIX_SKIP").is_some() && active.sink.get_pos().as_secs_f32()>0.6 {
                    engine.cmd(Cmd::Next);
                    assert!(engine.overlap.is_none() && engine.current.as_ref().is_some_and(|t| t.id=="2"));
                    assert!(engine.loaded && engine.pos()<0.25 && engine.song_tempo.is_none());
                    assert!(!engine.sink().unwrap().empty() && !engine.sink().unwrap().is_paused());
                    println!("muted audio device skip verified");
                    return;
                }
                if std::env::var_os("MUSIC_MIX_CANCEL").is_some() && active.sink.get_pos().as_secs_f32()>(plan.end-plan.start)*0.55 {
                    let before = engine.pos();
                    engine.cmd(Cmd::Crossfade(0));
                    assert!(engine.overlap.is_none() && engine.prefetch.is_some());
                    assert!(engine.current.as_ref().is_some_and(|track| track.id=="1"));
                    thread::sleep(Duration::from_millis(50));
                    assert!((engine.pos()-before).abs()<0.20,"cancel changed media position: {before} -> {}",engine.pos());
                    assert!(!engine.sink().unwrap().empty() && !engine.sink().unwrap().is_paused());
                    engine.cmd(Cmd::Seek(3.0));
                    thread::sleep(Duration::from_millis(30));
                    assert!((engine.pos()-3.0).abs()<0.30);
                    println!("muted audio device cancellation at {before:.3}, native playback and seek verified");
                    return;
                }
            }
            thread::sleep(engine.next_tick);
        }
        assert!(observed && engine.current.as_ref().is_some_and(|t| t.id == "2"));
        let elapsed = engine.pos();
        let expected = plan.cue + plan.tempo.map_or(plan.end-plan.start, |tempo| tempo.media_time(plan.end-plan.start));
        assert!((elapsed - expected).abs() < 0.85, "playback position {elapsed} expected {expected}");
        engine.cmd(Cmd::Seek(2.0));
        thread::sleep(Duration::from_millis(30));
        assert!((engine.pos() - 2.0).abs() < 0.30);
        println!("muted audio device handoff at {elapsed:.3}, seek verified");

    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cached_aac_uses_its_audible_outro_and_preserves_the_intro() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("beat.wav");
        let aac = dir.path().join("beat.m4a");
        let rate = 44_100u32;
        let count = rate * 20;
        let mut pcm = std::io::BufWriter::new(std::fs::File::create(&wav).unwrap());
        pcm.write_all(b"RIFF").unwrap();
        pcm.write_all(&(36 + 2 * count).to_le_bytes()).unwrap();
        pcm.write_all(b"WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00").unwrap();
        pcm.write_all(&rate.to_le_bytes()).unwrap();
        pcm.write_all(&(rate * 2).to_le_bytes()).unwrap();
        pcm.write_all(b"\x02\x00\x10\x00data").unwrap();
        pcm.write_all(&(count * 2).to_le_bytes()).unwrap();
        for i in 0..count {
            let t = i as f32 / rate as f32;
            let phase = (t - 0.5).rem_euclid(0.5);
            let x = if (0.5..19.0).contains(&t) {
                24000.0 * (-phase * 16.0).exp() * (65.0 * phase * std::f32::consts::TAU).sin()
            } else { 0.0 };
            pcm.write_all(&(x as i16).to_le_bytes()).unwrap();
        }
        pcm.flush().unwrap();
        let result = std::process::Command::new("/usr/bin/afconvert").args(["-f", "m4af", "-d", "aac"])
            .arg(&wav).arg(&aac).output().unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        let buffer = Buf::completed_bytes(std::fs::read(aac).unwrap());
        let probe = MixProbe::start(1, "next".to_owned(), 6, buffer.clone(), buffer, MixContext { duration: 20.0, next_duration: 20.0, position: 0.0 });
        let plan = probe.pending.unwrap().recv_timeout(Duration::from_secs(10)).unwrap().unwrap().plan;
        assert!((19.00..19.35).contains(&plan.end), "end {}", plan.end);
        assert!((0.32..0.57).contains(&plan.lead_in), "intro {}", plan.lead_in);
        assert!(plan.mix.bass);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires an audio output"]
    fn crossfade_pauses_seeks_and_hands_off_at_the_audible_position() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        let track = |id| crate::api::parse_track(&serde_json::json!({"id":id,"title":"Test","durationMs":4180})).unwrap();
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
        let buffer = Buf::completed_bytes(frame.repeat(160));
        let decode = || (buffer.clone(), Decoder::new(buffer.reader()).unwrap());
        let wait = |engine: &mut Engine, check: fn(&Engine) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(8);
            while !check(engine) {
                assert!(Instant::now() < deadline, "audio transition timed out at {}", engine.pos());
                engine.tick();
                thread::sleep(Duration::from_millis(15));
            }
        };
        engine.paused = false;
        engine.volume = 0.0;
        engine.source = Source::List { kind:ListKind::Album, id:"test".into(), title:String::new() };
        engine.list = Some(ListPlay { all:vec![track(1), track(2)].into(), deferred:Default::default(), after:After::Loop });
        engine.current = Some(track(1));
        engine.queue.push_back(track(2));
        engine.start_current();
        engine.play_loaded(decode());
        engine.prefetch = Some(("2".into(), decode()));
        engine.cmd(Cmd::Crossfade(3));
        engine.cmd(Cmd::Seek(2.7));
        engine.tick();
        assert!(engine.overlap.is_none() && engine.mix_probe.is_none());
        engine.cmd(Cmd::Seek(0.0));
        engine.shuffle = true;
        wait(&mut engine, |e| e.overlap.is_some());
        engine.cmd(Cmd::PlayPause);
        assert!(engine.sink().unwrap().is_paused() && engine.overlap.as_ref().unwrap().sink.is_paused());
        engine.cmd(Cmd::Seek(1.0));
        assert!(engine.overlap.is_none() && engine.prefetch.as_ref().is_some_and(|(id,_)| id == "2"));
        engine.resume();
        wait(&mut engine, |e| e.overlap.is_some());
        wait(&mut engine, |e| e.current.as_ref().is_some_and(|t| t.id == "2"));
        assert!(engine.pos() > 1.2 && engine.pos() < 3.0);
        assert!(engine.queue.is_empty() && engine.overlap.is_none());
        assert_eq!(engine.history.last().unwrap().id, "1");
    }

    fn test_engine() -> Engine {
        Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default())
    }

    fn test_song(id: u32) -> Track {
        crate::api::parse_track(&serde_json::json!({"id":id,"title":"Песня","artists":[{"id":id,"name":"Артист"}]})).unwrap()
    }

    #[test]
    fn shuffle_preserves_manual_requests_and_restores_remaining_order() {
        let mut e = test_engine();
        e.cmd(Cmd::PlayList {
            source: Source::List { kind: ListKind::Artist, id: "artist".into(), title: "Artist".into() },
            tracks: (1..=7).map(test_song).collect(), start: 1, selected: true, after: After::Loop,
        });
        e.cmd(Cmd::Enqueue { track: test_song(8), next: true });
        e.cmd(Cmd::Enqueue { track: test_song(9), next: false });
        e.cmd(Cmd::Shuffle(true));
        assert_eq!(e.queue.front().unwrap().id, "8");
        assert_eq!(e.queue.back().unwrap().id, "9");
        e.advance(End::Finished);
        e.rules.blocked.insert("5".into(), "Артист".into());
        e.cmd(Cmd::Shuffle(false));
        assert_eq!(e.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["3", "4", "6", "7", "9"]);
    }

    #[test]
    fn unchanged_queue_reuses_snapshot_but_metadata_changes_invalidate_it() {
        let mut e = test_engine();
        e.queue.push_back(test_song(1));
        e.sync();
        let first = e.sh().upcoming.clone();
        e.sync();
        assert!(Arc::ptr_eq(&first, &e.sh().upcoming));
        e.queue[0].title.push('!');
        e.sync();
        assert!(!Arc::ptr_eq(&first, &e.sh().upcoming));
    }

    #[test]
    fn back_then_forward_replays_the_same_song_despite_daily_filter() {
        let mut e = test_engine();
        e.history.push(test_song(1));
        e.current = Some(test_song(2));
        e.wave_history.record("2", crate::config::now_secs()).unwrap();
        e.queue.push_back(test_song(3));
        e.cmd(Cmd::Prev);
        assert_eq!(e.current.as_ref().unwrap().id, "1");
        e.cmd(Cmd::Next);
        assert_eq!(e.current.as_ref().unwrap().id, "2");
    }

    #[test]
    fn later_playback_requests_supersede_pending_artist_loads() {
        let player = Player {
            tx: mpsc::channel().0, shared: Default::default(), likes: Default::default(),
            eq: Default::default(), selection: Default::default(),
        };
        let first = player.select();
        let second = player.select();
        assert!(!player.selected(first));
        player.send(Cmd::Volume(0.5));
        assert!(player.selected(second));
        player.send(Cmd::TrackWave(test_song(7)));
        assert!(!player.selected(second));
        let next = player.select();
        player.send(Cmd::Logout);
        assert!(!player.selected(next));
    }

    #[test]
    fn likes_queue_continues_beyond_the_eight_preview_rows() {
        let mut e = test_engine();
        let tracks: Arc<[Track]> = (1..=15).map(test_song).collect();
        e.cmd(Cmd::PlayList {
            source: Source::List { kind: ListKind::Likes, id: "likes".into(), title: "Мне нравится".into() },
            tracks:tracks.clone(), start:7, selected:true, after:After::Wave(Source::Wave),
        });
        assert!(Arc::ptr_eq(&tracks, &e.list.as_ref().unwrap().all));
        assert_eq!(e.current.as_ref().unwrap().id, "8");
        e.advance(End::Finished);
        assert_eq!(e.current.as_ref().unwrap().id, "9");
        assert_eq!(e.queue.back().unwrap().id, "15");
    }

    #[test]
    fn retry_restarts_failed_track_only_once() {
        let mut e = test_engine();
        e.current = Some(test_song(3));
        e.errors_in_row = 4;
        e.on_load_error("offline".into());
        let generation = e.gen;
        assert!(e.paused && !e.sh().loading);
        e.cmd(Cmd::PlayPause);
        assert!(!e.paused && e.sh().loading);
        assert_eq!(e.gen, generation + 1);
        e.resume();
        assert_eq!(e.gen, generation + 1);
    }

    #[test]
    fn prefetch_obeys_pause_blocks_and_retry_budget() {
        let mut e = test_engine();
        let t = test_song(1);
        e.paused = true;
        assert!(!e.can_prefetch(&t));
        e.paused = false;
        e.rules.blocked.insert("1".into(), "Артист".into());
        assert!(!e.can_prefetch(&t));
        e.rules.blocked.clear();
        e.queue.push_back(t.clone());
        for attempt in 1..=3 {
            assert!(e.can_prefetch(&t));
            e.prefetching = Some(t.id.clone());
            e.handle(Msg::Prefetch { id:t.id.clone(), revision:e.prefetch_revision, res:Err("offline".into()) });
            assert!(!e.can_prefetch(&t));
            let (_, deadline, count) = e.prefetch_failure.as_mut().unwrap();
            assert_eq!(*count, attempt);
            *deadline = Instant::now();
        }
        assert!(!e.can_prefetch(&t));
        assert!(e.can_prefetch(&test_song(2)));
    }

    #[test]
    fn like_failure_rolls_back_and_previous_login_cannot_mutate_new_account() {
        let mut e = test_engine();
        let session = e.account_generation;
        e.pending_likes.insert("1".into());
        e.set_liked("1", true);
        e.handle(Msg::LikeSaved { session, track:test_song(1), liked:true, result:Err("offline".into()) });
        assert!(!e.likes.lock().unwrap().contains("1"));
        assert!(e.sh().like_notice.is_none());
        e.handle(Msg::LikeSaved { session, track:test_song(2), liked:false, result:Ok(()) });
        e.handle(Msg::Likes(session, Ok(vec!["2".into(), "3".into()])));
        assert_eq!(*e.likes.lock().unwrap(), HashSet::from(["3".into()]));
        e.cmd(Cmd::Logout);
        e.handle(Msg::Likes(session, Ok(vec!["1".into()])));
        e.handle(Msg::LikeSaved { session, track:test_song(4), liked:false, result:Err("offline".into()) });
        assert!(e.likes.lock().unwrap().is_empty());
        assert!(e.sh().like_notice.is_none());
    }

    #[test]
    fn manual_queue_ends_without_fetching_another_wave() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        let track = |id| crate::api::parse_track(&serde_json::json!({"id":id, "title":"Песня"})).unwrap();
        engine.queue.push_back(track(3));
        engine.cmd(Cmd::Enqueue { track: track(2), next: true });
        engine.resume();
        assert_eq!(engine.current.as_ref().unwrap().id, "2");
        assert!(matches!(engine.source, Source::List { .. }));
        engine.advance(End::Finished);
        assert!(engine.paused && engine.current.is_none() && engine.queue.is_empty() && !engine.sh().loading);
    }

    #[test]
    fn search_track_starts_a_track_wave_instead_of_the_search_results() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        let track = |id| crate::api::parse_track(&serde_json::json!({"id":id,"title":"Песня"})).unwrap();
        engine.queue.push_back(track(99));
        engine.cmd(Cmd::TrackWave(track(2)));
        assert_eq!(engine.current.as_ref().unwrap().id, "2");
        assert_eq!(engine.source.station(), Some("track:2"));
        assert!(engine.list.is_none() && engine.queue.is_empty());
        engine.on_batch(Batch {
            tracks: vec![track(7), track(8)], batch_id: "recommendations".into(),
            session: "track-session".into(), liked: Vec::new(), seeds: None,
        }, false);
        assert_eq!(engine.current.as_ref().unwrap().id, "2");
        engine.advance(End::Finished);
        assert_eq!(engine.current.as_ref().unwrap().id, "7");
        assert_eq!(engine.source.station(), Some("track:2"));
        assert!(engine.list.is_none());
        engine.advance(End::Skip);
        assert_eq!(engine.current.as_ref().unwrap().id, "8");
    }

    #[test]
    fn artist_queue_continues_from_fifth_to_sixth_and_seventh_tracks() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        let tracks = (1..=7).map(|id| crate::api::parse_track(&serde_json::json!({"id":id,"title":"Песня"})).unwrap()).collect();
        engine.cmd(Cmd::PlayList {
            source: Source::List { kind: ListKind::Artist, id: "artist".into(), title: "Artist".into() },
            tracks, start: 4, selected: true, after: After::Loop,
        });
        assert_eq!(engine.current.as_ref().unwrap().id, "5");
        engine.advance(End::Finished);
        assert_eq!(engine.current.as_ref().unwrap().id, "6");
        engine.advance(End::Skip);
        assert_eq!(engine.current.as_ref().unwrap().id, "7");
        assert!(matches!(engine.source, Source::List { kind: ListKind::Artist, .. }));
    }

    #[test]
    fn album_starts_at_selected_row_and_honors_explicit_repeat() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        let tracks = (1..=3).map(|id| crate::api::parse_track(&serde_json::json!({"id":id,"title":"Песня"})).unwrap()).collect();
        engine.cmd(Cmd::PlayList { source:Source::List { kind:ListKind::Album, id:"a".into(), title:"A".into() },
            tracks, start:1, selected:true, after:After::Wave(Source::Wave) });
        assert_eq!(engine.current.as_ref().unwrap().id, "2");
        engine.advance(End::Finished);
        assert_eq!(engine.current.as_ref().unwrap().id, "3");
        engine.advance(End::Finished);
        assert!(engine.current.is_none() && engine.paused && !engine.sh().loading);
        engine.cmd(Cmd::Repeat(Repeat::All));
        engine.resume();
        assert_eq!(engine.current.as_ref().unwrap().id, "1");
    }

    #[test]
    fn wave_filters_duplicates_before_playback_and_bounds_empty_batches() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        engine.wave_history.record("7", crate::config::now_secs()).unwrap();
        let batch = |ids: &[i32]| Batch {
            tracks: ids.iter().map(|id| crate::api::parse_track(&serde_json::json!({"id":id,"title":"Песня"})).unwrap()).collect(),
            batch_id: String::new(), liked:Vec::new(), session:String::new(), seeds:None,
        };
        engine.on_batch(batch(&[7,8,8]), false);
        assert_eq!(engine.current.as_ref().unwrap().id, "8");
        assert!(engine.queue.is_empty());
        for _ in 0..4 { engine.on_batch(batch(&[7]), false); }
        assert_eq!(engine.filtered_cursor.as_deref(), Some("7"));
        engine.advance(End::Finished);
        assert!(engine.current.is_none() && engine.paused && !engine.sh().loading);
    }

    #[test]
    fn shared_wave_tracks_do_not_enter_personal_queue_history() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        let track = crate::api::parse_track(&serde_json::json!({"id":1,"title":"fixture"})).unwrap();
        engine.set_source(Source::SharedWave {
            id: "room".into(),
            seeds: vec![WAVE.into(), "fixture:shared".into()],
            title: "Совместная".into(),
        });
        assert!(engine.source.private_wave());
        assert!(!engine.source.personal_wave());
        engine.current = Some(track.clone());
        engine.history.push(track);
        engine.start_wave(Source::Wave, false);
        assert!(engine.history.is_empty());
        assert!(engine.current.is_none());
        assert!(engine.rotor_queue().is_empty());
    }

    /// Сетевой тест: ссылка на поток → скачивание → декодирование (без токена — 30-сек превью).
    #[test]
    #[ignore]
    fn stream_and_decode() {
        let api = Api::new("");
        let url = api.stream_url("57703").expect("stream url");
        let bytes = api.fetch_bytes(&url).expect("download");
        assert!(bytes.len() > 50_000);
        let dec = Decoder::new(Cursor::new(bytes)).expect("decode");
        let samples = dec.take(44100).count();
        assert!(samples > 1000);
    }
}

#[cfg(test)]
#[test]
fn explicit_filter_survives_repeat_and_previous() {
    let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let blocked = crate::api::parse_track(&serde_json::json!({"id":1,"title":"E","explicit":true})).unwrap();
    let allowed = crate::api::parse_track(&serde_json::json!({"id":2,"title":"A"})).unwrap();
    let previous = crate::api::ALLOW_EXPLICIT.swap(false, std::sync::atomic::Ordering::Relaxed);
    engine.list = Some(ListPlay { deferred: VecDeque::new(), all: vec![blocked.clone(), allowed.clone()].into(), after: After::Loop });
    engine.repeat = Repeat::All;
    engine.play_from_queue();
    let repeated = engine.current.take().map(|t| t.id);
    engine.history = vec![allowed, blocked];
    engine.prev();
    let previous_track = engine.current.take().unwrap().id;
    let explicit = engine.list.as_ref().unwrap().all[0].clone();
    engine.list.as_mut().unwrap().all = vec![explicit.clone()].into();
    engine.list.as_mut().unwrap().after = After::Wave(Source::Wave);
    engine.repeat = Repeat::Off;
    engine.queue = VecDeque::from([explicit]);
    engine.play_from_queue();
    engine.set_allow_explicit(true);
    engine.cmd(Cmd::PlayPause);
    let resumed = engine.current.take().map(|t| t.id);
    // Список только из 18+ при выключенном фильтре не включается и не трогает текущий трек.
    crate::api::ALLOW_EXPLICIT.store(false, std::sync::atomic::Ordering::Relaxed);
    let kept = engine.list.as_ref().unwrap().all[0].clone();
    let mut other = kept.clone();
    other.id = "3".into();
    engine.current = Some(kept.clone());
    engine.cmd(Cmd::PlayList { source: Source::Wave, tracks: vec![other, kept].into(), start: 1, selected: true, after: After::Loop });
    let still = engine.current.as_ref().map(|t| t.id.clone());
    let told = engine.sh().error.is_some();
    crate::api::ALLOW_EXPLICIT.store(previous, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(still.as_deref(), Some("1"));
    assert!(told);
    assert_eq!(resumed.as_deref(), Some("1"));
    assert_eq!(repeated.as_deref(), Some("2"));
    assert_eq!(previous_track, "2");
}
