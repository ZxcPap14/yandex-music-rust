//! Данные страниц: грузятся в фоне по ключу, пока грузятся свежие — показываются старые.

use crate::api::{Album, Api, Artist, ArtistFull, Collection, Lyrics, Playlist, Res, Search, SearchLanding, Track};
use crate::config::log;
use crate::player::ListKind;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub struct ListData {
    pub kind: ListKind,
    pub title: String,
    pub covers: Vec<String>,
    pub tracks: Arc<[Track]>,
    pub familiar_albums: Vec<crate::api::Card>,
    pub playlist: Option<Playlist>,
    pub album: Option<Album>,
    /// Полный список «Популярных треков» исполнителя.
    pub artist: Option<Artist>,
}

pub enum Data {
    Search(Search),
    Artist(ArtistFull),
    SearchLanding(SearchLanding),
    SearchSuggestions(Vec<String>),
    List(ListData),
    Playlists(Vec<Playlist>),
    Lyrics(Lyrics),
    Collection(Collection),
    Skeleton(crate::landing::Skeleton),
    Block(crate::landing::LBlock),
    History(Vec<crate::history::Day>),
}

struct Slot {
    lyrics_track: Option<Track>,
    data: Option<Result<Arc<Data>, String>>,
    loading: bool,
    refresh_again: bool,
    at: Instant,
}

type Work = Box<dyn FnOnce() + Send>;

pub(crate) fn background(task: impl FnOnce() + Send + 'static) {
    static POOL: std::sync::LazyLock<std::sync::mpsc::Sender<Work>> = std::sync::LazyLock::new(|| {
        let (send, receive) = std::sync::mpsc::channel::<Work>();
        let receive = Arc::new(Mutex::new(receive));
        for _ in 0..6 {
            let receive = receive.clone();
            std::thread::spawn(move || loop {
                let job = receive.lock().unwrap().recv();
                match job {
                    Ok(run) => run(),
                    Err(_) => break,
                }
            });
        }
        send
    });
    let _ = POOL.send(Box::new(task));
}

type Store = Arc<Mutex<HashMap<String, Slot>>>;

fn trim_store(store: &mut HashMap<String, Slot>, current: &str, limit: usize) {
    let count = |slot: &Slot| match slot.data.as_ref().and_then(|d| d.as_ref().ok()).map(Arc::as_ref) {
        Some(Data::List(list)) => list.tracks.len(),
        _ => 0,
    };
    let mut tracks = store.values().map(count).sum::<usize>();
    while store.len() > 80 || tracks > limit {
        let oldest = store.iter()
            .filter(|(k, slot)| k.as_str() != current && !slot.loading && (store.len() > 80 || count(slot) > 0))
            .min_by_key(|(_, slot)| slot.at).map(|(key, _)| key.clone());
        let Some(key) = oldest else { break };
        if let Some(slot) = store.remove(&key) { tracks -= count(&slot); }
    }
}
pub type Toast = Arc<Mutex<Option<(String, Instant)>>>;
pub type Notify = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct Net {
    pub api: Api,
    pub uid: String,
    store: Store,
    notify: Notify,
    pub toast: Toast,
}

fn plural(n: u64, one: &str, few: &str, many: &str) -> String {
    let (m10, m100) = (n % 10, n % 100);
    let w = if m10 == 1 && m100 != 11 {
        one
    } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
        few
    } else {
        many
    };
    format!("{} {w}", group_digits(n))
}

/// «6 441 232»: разряды через пунктуационный пробел U+2008 — он шире обычного
/// (0,26 em против 0,2 в YS Text), числа читаются легче.
pub fn group_digits(n: u64) -> String {
    let d = n.to_string();
    let mut out = String::with_capacity(d.len() + d.len() / 3 * 3);
    for (i, ch) in d.chars().enumerate() {
        if i > 0 && (d.len() - i).is_multiple_of(3) {
            out.push('\u{2008}');
        }
        out.push(ch);
    }
    out
}

pub fn tracks_word(n: u64) -> String {
    plural(n, "трек", "трека", "треков")
}

pub fn listeners_word(n: u64) -> String {
    format!("{} в месяц", plural(n, "слушатель", "слушателя", "слушателей"))
}

fn fetch(api: &Api, uid: &str, key: &str, track: Option<&Track>) -> Res<Data> {
    let (kind, arg) = key.split_once(':').unwrap_or((key, ""));
    match kind {
        "scsearch" => {
            let (_, text) = arg.split_once(':').unwrap_or(("all", arg));
            crate::sc::search(text).map(Data::Search)
        }
        "search" => {
            let (t, text) = arg.split_once(':').unwrap_or(("all", arg));
            api.search(text, t).map(Data::Search)
        }
        "artist" => api.artist_full(arg).map(Data::Artist),
        "search-landing" => api.search_landing().map(Data::SearchLanding),
        "search-suggestions" => api.search_suggestions().map(Data::SearchSuggestions),
        "album" => api.album(arg).map(|(a, tracks)| {
            Data::List(ListData {
                kind: ListKind::Album,
                title: a.title.clone(),
                covers: a.cover.iter().cloned().collect(),
                tracks: tracks.into(),
                familiar_albums: Vec::new(),
                playlist: None,
                album: Some(a),
                artist: None,
            })
        }),
        "playlist" => {
            let (owner, k) = arg.split_once(':').ok_or("плохой ключ плейлиста")?;
            api.playlist(owner, k).map(|(p, tracks)| {
                Data::List(ListData {
                    kind: ListKind::Playlist,
                    title: p.title.clone(),
                    covers: p.covers.clone(),
                    tracks: tracks.into(),
                    familiar_albums: Vec::new(),
                    playlist: Some(p),
                    album: None,
                    artist: None,
                })
            })
        }
        "likes" => api.liked_tracks(uid).map(|tracks| {
            Data::List(ListData {
                kind: ListKind::Likes,
                title: "Мне нравится".into(),
                covers: api.likes_cover(uid).into_iter().collect(),
                tracks: tracks.into(),
                familiar_albums: Vec::new(),
                playlist: None,
                album: None,
                artist: None,
            })
        }),
        "artist-tracks" | "familiar" => {
            let info = api.get_raw(&format!("/artists/{arg}/info"))?;
            let a = info.get("artist").and_then(crate::api::parse_artist).ok_or("нет данных об исполнителе")?;
            let (tracks, familiar_albums) = if kind == "familiar" {
                api.familiar(arg)?
            } else {
                (api.artist_tracks(arg)?, Vec::new())
            };
            Ok(Data::List(ListData {
                kind: ListKind::Artist,
                title: a.name.clone(),
                covers: a.cover.iter().cloned().collect(),
                tracks: tracks.into(),
                familiar_albums,
                playlist: None,
                album: None,
                artist: Some(a),
            }))
        }
        "playlists" => api.playlists(uid).map(Data::Playlists),
        "lyrics" => api.lyrics(track.ok_or("нет метаданных трека")?).map(Data::Lyrics),
        "collection" => api.collection(uid).map(Data::Collection),
        "history" => crate::history::load(api).map(Data::History),
        "skeleton" => {
            let v = api.get_raw(&format!("/landing/skeleton/{arg}?showWizard=false"))?;
            let tabs = v
                .pointer("/blocks")
                .and_then(|b| b.as_array())
                .and_then(|a| a.iter().find_map(|b| b.pointer("/data/source/uri").and_then(|u| u.as_str()).filter(|u| u.ends_with("/tabs"))))
                .and_then(|u| api.get_raw(u).ok());
            Ok(Data::Skeleton(crate::landing::parse_skeleton(&v, tabs.as_ref())))
        }
        "lblock" => {
            let (kind, uri) = arg.split_once('|').ok_or("плохой ключ блока")?;
            api.get_raw(uri).map(|v| Data::Block(crate::landing::parse_block(kind, &v)))
        }
        _ => Err(format!("неизвестный ключ {key}")),
    }
}

/// Размер пачки «Мне нравится» на десктопе: первая порция приходит быстро, остальные догружаются в фоне.
const LIKES_CHUNK: usize = 40;

/// Пачка лайков: `ids` → треки в том же порядке (как `Api::liked_tracks`), с фолбэком антицензора.
fn likes_chunk(api: &Api, ids: &[String]) -> Res<Vec<Track>> {
    let mut found: HashMap<String, Track> = api.tracks(ids)?.into_iter().map(|t| (t.id.clone(), t)).collect();
    let enabled = crate::anticensor::enabled();
    Ok(ids
        .iter()
        .filter_map(|id| {
            found
                .remove(id)
                .or_else(|| crate::anticensor::list_track(&serde_json::json!({ "id": id }), enabled))
        })
        .collect())
}

/// «Мне нравится» на десктопе: `liked_ids` → пачки `tracks` по [`LIKES_CHUNK`].
/// После каждой пачки в слот кладётся новый `Data::List` и зовётся `notify`, поэтому строки
/// появляются по мере загрузки (как на Android), а не после ожидания всех треков.
fn fetch_likes_progressive(api: &Api, uid: &str, store: &Store, cache_key: &str, notify: &Notify) -> Res<Data> {
    let ids = api.liked_ids(uid)?;
    let covers: Vec<String> = api.likes_cover(uid).into_iter().collect();
    let make = |tracks: Vec<Track>| {
        Data::List(ListData {
            kind: ListKind::Likes,
            title: "Мне нравится".into(),
            covers: covers.clone(),
            tracks: tracks.into(),
            familiar_albums: Vec::new(),
            playlist: None,
            album: None,
            artist: None,
        })
    };
    let mut tracks: Vec<Track> = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(LIKES_CHUNK) {
        tracks.extend(likes_chunk(api, chunk)?);
        // Промежуточная версия: слот остаётся loading, но уже отдаёт то, что успели загрузить.
        let mut st = store.lock().unwrap();
        let Some(slot) = st.get_mut(cache_key) else { break };
        slot.data = Some(Ok(Arc::new(make(tracks.clone()))));
        drop(st);
        notify();
    }
    Ok(make(tracks))
}

impl Net {
    pub fn new(api: Api, uid: String, notify: Notify) -> Self {
        Net { api, uid, store: Default::default(), notify, toast: Default::default() }
    }

    pub fn same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.store, &other.store)
    }

    pub fn invalidate_idle(&self, key: &str) {
        let cache_key = Self::cache_key(key);
        let mut store = self.store.lock().unwrap();
        if let Some(slot) = store.get_mut(cache_key.as_ref()) {
            if slot.loading { slot.refresh_again = true; } else { store.remove(cache_key.as_ref()); }
        }
    }

    pub fn retry_failed(&self, key: &str) {
        let cache_key = Self::cache_key(key);
        let mut store = self.store.lock().unwrap();
        if store.get(cache_key.as_ref()).is_some_and(|s| !s.loading && matches!(s.data, Some(Err(_)))) {
            store.remove(cache_key.as_ref());
        }
    }

    fn cache_key(key: &str) -> std::borrow::Cow<'_, str> {
        if matches!(key.split(':').next(), Some("album" | "lyrics" | "playlist" | "likes" | "familiar")) {
            format!("{key}@{}", crate::anticensor::revision()).into()
        } else {
            key.into()
        }
    }

    /// None — ещё грузится.
    pub fn get(&self, key: &str) -> Option<Result<Arc<Data>, String>> {
        self.get_with_track(key, None)
    }

    pub fn get_with_track(&self, key: &str, track: Option<&Track>) -> Option<Result<Arc<Data>, String>> {
        let mut st = self.store.lock().unwrap();
        let cache_key = Self::cache_key(key);
        if let Some(s) = st.get_mut(cache_key.as_ref()) {
            if s.loading || !matches!(s.data, Some(Err(_))) || s.at.elapsed().as_secs() < 15 {
                if !matches!(s.data, Some(Err(_))) { s.at = Instant::now(); }
                return s.data.clone();
            }
        }
        st.insert(cache_key.to_string(), Slot { lyrics_track: track.cloned(), data: None, loading: true, refresh_again: false, at: Instant::now() });
        drop(st);
        self.load(key, cache_key.into_owned(), track.cloned());
        None
    }

    /// Есть ли ключ в кэше (загружен или грузится), без запроса.
    pub fn peek(&self, key: &str) -> Option<()> {
        self.store.lock().unwrap().contains_key(Self::cache_key(key).as_ref()).then_some(())
    }

    pub fn is_loading(&self, key: &str) -> bool {
        self.store.lock().unwrap().get(Self::cache_key(key).as_ref()).is_some_and(|slot| slot.loading)
    }

    pub fn refresh(&self, key: &str) {
        let mut st = self.store.lock().unwrap();
        let cache_key = Self::cache_key(key);
        let track = match st.get_mut(cache_key.as_ref()) {
            Some(s) if s.loading => { s.refresh_again = true; return; }
            Some(s) => { s.loading = true; s.lyrics_track.clone() }
            None => return,
        };
        drop(st);
        self.load(key, cache_key.into_owned(), track);
    }

    fn load(&self, key: &str, cache_key: String, track: Option<Track>) {
        let (api, uid, store, notify, key) = (self.api.clone(), self.uid.clone(), self.store.clone(), self.notify.clone(), key.to_string());
        background(move || loop {
            let res = if key == "likes" {
                fetch_likes_progressive(&api, &uid, &store, &cache_key, &notify)
            } else {
                fetch(&api, &uid, &key, track.as_ref())
            }
            .map(Arc::new);
            if let Err(e) = &res {
                log(format!("{key}: {e}"));
            }
            let mut st = store.lock().unwrap();
            let Some(slot) = st.get_mut(&cache_key) else { return };
            match (&slot.data, res) {
                (Some(Ok(_)), Err(_)) => {}
                (_, res) => slot.data = Some(res),
            }
            if std::mem::take(&mut slot.refresh_again) { continue; }
            slot.at = Instant::now();
            slot.loading = false;
            if st.len() > 80 || matches!(st[&cache_key].data.as_ref(), Some(Ok(d)) if matches!(d.as_ref(), Data::List(_))) {
                trim_store(&mut st, &cache_key, 20_000);
            }
            drop(st);
            notify();
            break;
        });
    }

    pub fn say(&self, msg: impl Into<String>) {
        *self.toast.lock().unwrap() = Some((msg.into(), Instant::now()));
        (self.notify)();
    }

    /// `what` — название для тоста: трек, альбом или плейлист целиком.
    pub fn add_to_playlist(&self, pl: &Playlist, tracks: Vec<Track>, what: String) {
        let (me, pl) = (self.clone(), pl.clone());
        background(move || match me.api.add_to_playlist(&me.uid, &pl.kind, &tracks) {
            Ok(()) => {
                me.say(format!("«{what}» добавлен в «{}»", pl.title));
                me.refresh(&format!("playlist:{}:{}", pl.uid, pl.kind));
                me.refresh("playlists");
            }
            Err(e) => me.say(format!("Не удалось добавить в плейлист: {e}")),
        });
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_discards_only_failures_and_sessions_are_isolated() {
        let api = Api::new("");
        let net = Net::new(api.clone(), "1".into(), Arc::new(|| {}));
        assert!(net.same_session(&net.clone()));
        assert!(!net.same_session(&Net::new(api, "1".into(), Arc::new(|| {}))));
        let key = Net::cache_key("album:42").into_owned();
        net.store.lock().unwrap().insert(key, Slot {
            lyrics_track:None, data:Some(Err("offline".into())), loading:false, refresh_again:false, at:Instant::now(),
        });
        assert!(matches!(net.get("album:42"), Some(Err(_))));
        net.retry_failed("album:42");
        assert!(net.peek("album:42").is_none());
    }

    #[test]
    fn list_cache_keeps_recent_results_and_active_loads() {
        let mut store = HashMap::new();
        for key in ["old", "new", "loading"] {
            let item = Data::List(ListData {
                kind:ListKind::Likes, title:String::new(), covers:vec![], familiar_albums:vec![],
                tracks:vec![crate::api::parse_track(&serde_json::json!({"id":1,"title":"A"})).unwrap()].into(),
                album:None, playlist:None, artist:None,
            });
            store.insert(key.to_string(), Slot {
                lyrics_track:None, data:Some(Ok(Arc::new(item))), loading:key == "loading", refresh_again:false, at:Instant::now(),
            });
        }
        trim_store(&mut store, "new", 1);
        assert!(store.contains_key("loading") && store.contains_key("new") && !store.contains_key("old"));
    }

    #[test]
    fn words() {
        assert_eq!(tracks_word(1), "1 трек");
        assert_eq!(tracks_word(3), "3 трека");
        assert_eq!(tracks_word(11), "11 треков");
        assert_eq!(listeners_word(1964082), "1\u{2008}964\u{2008}082 слушателя в месяц");
    }
}
