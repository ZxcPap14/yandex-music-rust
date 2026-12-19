mod catalog;

use crate::{audio_decoder::Decoder, stream::Buf};
use reqwest::blocking::Client;
use std::sync::{mpsc, Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

pub(crate) use catalog::{count, refresh};
use catalog::{lookup, Recording};

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(true);
static REVISION: AtomicUsize = AtomicUsize::new(1);

pub(crate) fn set_enabled(enabled: bool) {
    if ENABLED.swap(enabled, Ordering::Relaxed) != enabled {
        invalidate();
    }
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed) && crate::api::allow_explicit()
}

pub(crate) fn revision() -> usize {
    REVISION.load(Ordering::Relaxed)
}

pub(crate) fn invalidate() {
    REVISION.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn has_lyrics(track: &crate::api::Track) -> bool {
    // SoundCloud / YouTube Music: текст ищем в LRCLIB по названию и исполнителю.
    if track.id.starts_with("sc:") || track.id.starts_with("yt:") || track.id.starts_with("vk:") {
        return !track.title.trim().is_empty() && !track.artists.trim().is_empty();
    }
    track.lyrics
        || (enabled()
            && (catalog::lyrics_url(&track.id).is_some()
                || !track.title.is_empty()
                    && !track.artists.is_empty()
                    && !track.album_title.is_empty()
                    && track.duration_ms > 0))
}

/// Текст песни из LRCLIB для треков SoundCloud/YouTube (альбома может не быть):
/// поиск по названию и исполнителю, выбор ближайшего по длительности варианта.
pub(crate) fn public_lyrics_any(track: &crate::api::Track) -> Option<crate::api::Lyrics> {
    let artist = track.artists.trim();
    let title = track.title.trim();
    if artist.is_empty() || title.is_empty() {
        return None;
    }
    let http = lyrics_client()?;
    let search = |params: &[(&str, &str)]| -> Option<Vec<serde_json::Value>> {
        let response = http
            .get("https://lrclib.net/api/search")
            .header("User-Agent", concat!("music-rust/", env!("CARGO_PKG_VERSION")))
            .query(params)
            .send()
            .ok()?
            .error_for_status()
            .ok()?;
        serde_json::from_slice(&catalog::read_bounded(response, 1024 * 1024).ok()?).ok()
    };
    let norm = |s: &str| s.trim().to_lowercase();
    let want_title = norm(title);
    let want_artist = norm(artist);
    let duration = track.duration_ms as f64 / 1000.0;
    let matches = |d: &serde_json::Value| {
        if d["instrumental"].as_bool() == Some(true) {
            return false;
        }
        let got_title = norm(d["trackName"].as_str().unwrap_or(""));
        let got_artist = norm(d["artistName"].as_str().unwrap_or(""));
        if got_title.is_empty() || want_title.is_empty() {
            return false;
        }
        let title_ok = got_title == want_title || got_title.contains(&want_title) || want_title.contains(&got_title);
        let artist_ok = got_artist == want_artist
            || got_artist.contains(&want_artist)
            || want_artist.split(&[',', '&'][..]).any(|a| !a.trim().is_empty() && got_artist.contains(a.trim()));
        let duration_ok = duration <= 0.0 || d["duration"].as_f64().is_none_or(|x| (x - duration).abs() <= 5.0);
        title_ok && artist_ok && duration_ok
    };
    let mut items = search(&[("track_name", title), ("artist_name", artist)]).unwrap_or_default();
    if !items.iter().any(&matches) {
        items = search(&[("track_name", title)]).unwrap_or_default();
    }
    let score = |d: &serde_json::Value| {
        let got = d["duration"].as_f64();
        let missing = if got.is_none() { 1000.0 } else { 0.0 };
        (got.unwrap_or(duration) - duration).abs() + missing
    };
    let mut candidates: Vec<&serde_json::Value> = items.iter().filter(|d| matches(d)).collect();
    candidates.sort_by(|a, b| score(a).partial_cmp(&score(b)).unwrap_or(std::cmp::Ordering::Equal));
    for best in candidates {
        let parsed = best["syncedLyrics"]
            .as_str()
            .and_then(|s| parse_lyrics_file("song.lrc", s.as_bytes()))
            .or_else(|| best["plainLyrics"].as_str().and_then(|s| parse_lyrics_file("song.txt", s.as_bytes())));
        if let Some(mut lyrics) = parsed {
            lyrics.source = "LRCLIB".to_owned();
            return Some(lyrics);
        }
    }
    // LRCLIB ничего не нашёл: для YouTube-трека берём субтитры (сначала ручные, иначе авто).
    if let Some(vid) = track.id.strip_prefix("yt:") {
        return crate::yt::caption_lyrics(vid);
    }
    None
}

pub(crate) fn lyrics(track: &str) -> Option<crate::api::Lyrics> {
    if !enabled() {
        return None;
    }
    let url = catalog::lyrics_url(track)?;
    let http = lyrics_client()?;
    let response = http.get(&url).send().ok()?.error_for_status().ok()?;
    let bytes = catalog::read_bounded(response, 512 * 1024).ok()?;
    parse_lyrics_file(&url, &bytes)
}

fn lyrics_client() -> Option<&'static Client> {
    static HTTP: OnceLock<Option<Client>> = OnceLock::new();
    HTTP.get_or_init(|| {
        crate::http_tls::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!(
                "music-rust/",
                env!("CARGO_PKG_VERSION"),
                " (",
                env!("CARGO_PKG_REPOSITORY"),
                ")"
            ))
            .timeout(Duration::from_secs(5))
            .build()
            .ok()
    })
    .as_ref()
}

pub(crate) fn public_lyrics(track: &crate::api::Track) -> Option<crate::api::Lyrics> {
    if !enabled() || track.album_title.is_empty() || track.duration_ms == 0 {
        return None;
    }
    let title = if track.version.is_empty() {
        track.title.clone()
    } else {
        format!("{} ({})", track.title, track.version)
    };
    let duration = (track.duration_ms as f64 / 1000.0).round();
    let response = lyrics_client()?
        .get("https://lrclib.net/api/get")
        .query(&[
            ("artist_name", track.artists.as_str()),
            ("track_name", title.as_str()),
            ("album_name", track.album_title.as_str()),
            ("duration", &duration.to_string()),
        ])
        .send()
        .ok()?
        .error_for_status()
        .ok()?;
    let data: serde_json::Value =
        serde_json::from_slice(&catalog::read_bounded(response, 1024 * 1024).ok()?).ok()?;
    let matches = |field: &str, value: &str| {
        data[field]
            .as_str()
            .is_some_and(|s| s.trim().to_lowercase() == value.trim().to_lowercase())
    };
    if !matches("artistName", &track.artists)
        || !matches("trackName", &title)
        || !matches("albumName", &track.album_title)
        || data["instrumental"].as_bool() == Some(true)
        || (data["duration"].as_f64()? - duration).abs() > 2.0
    {
        return None;
    }
    let mut lyrics = data["syncedLyrics"]
        .as_str()
        .and_then(|s| parse_lyrics_file("song.lrc", s.as_bytes()))
        .or_else(|| parse_lyrics_file("song.txt", data["plainLyrics"].as_str()?.as_bytes()))?;
    lyrics.source = "LRCLIB".to_owned();
    Some(lyrics)
}

fn parse_lyrics_file(url: &str, bytes: &[u8]) -> Option<crate::api::Lyrics> {
    let body = std::str::from_utf8(bytes)
        .ok()?
        .trim_start_matches('\u{feff}');
    let path = url.split(['?', '#']).next()?;
    let mut lyrics = crate::api::Lyrics {
        source: "Анти-цензура".into(),
        ..Default::default()
    };
    if path.ends_with(".txt") {
        lyrics.text = body
            .trim()
            .lines()
            .map(|line| line.trim_end().to_owned())
            .collect();
    } else if path.ends_with(".lrc") {
        lyrics.synced = crate::api::parse_lrc(body);
    }
    (!lyrics.synced.is_empty() || !lyrics.text.is_empty()).then_some(lyrics)
}

fn catalog_row(id: u64, mut row: serde_json::Value) -> Option<serde_json::Value> {
    use serde_json::json;
    let (patch, duration) = catalog::album_patch(id)?;
    for field in ["title", "artists", "coverUri", "durationMs"] {
        if let Some(value) = patch.get(field).filter(|v| !v.is_null()) {
            row[field] = value.clone();
        }
    }
    if duration > 0 && row["durationMs"].as_u64().unwrap_or(0) == 0 {
        row["durationMs"] = json!(duration);
    }
    row["id"] = json!(id);
    Some(row)
}

pub(crate) fn list_track(row: &serde_json::Value, enabled: bool) -> Option<crate::api::Track> {
    if let Some(track) = crate::api::parse_track(row) {
        return Some(track);
    }
    if !enabled || crate::api::advertised(row) { return None; }
    let id = row["id"].as_u64().or_else(|| row["id"].as_str()?.parse().ok())?;
    let patched = catalog_row(id, row.clone())?;
    catalog_track(patched)
}

fn catalog_track(mut row: serde_json::Value) -> Option<crate::api::Track> {
    if row["title"].as_str().is_none_or(str::is_empty) { return None; }
    row["available"] = true.into();
    row["explicit"] = true.into();
    let mut track = crate::api::parse_track(&row)?;
    track.catalog_only = true;
    Some(track)
}

pub(crate) fn restore_album_with_mode(
    album: &serde_json::Value,
    enabled: bool,
    fetch: impl FnOnce(&[String]) -> Vec<serde_json::Value>,
) -> Vec<crate::api::Track> {
    use serde_json::{json, Value};
    use std::collections::{HashMap, HashSet};
    let native: Vec<&Value> = album["volumes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .collect();
    let tracks: Vec<_> = native
        .iter()
        .filter_map(|row| crate::api::parse_track(row))
        .collect();
    if !enabled {
        return tracks;
    }
    let id = |v: &Value| v.as_u64().or_else(|| v.as_str()?.parse().ok());
    let Some(album_id) = id(&album["id"]) else {
        return tracks;
    };
    let native_ids = native.iter().filter_map(|row| id(&row["id"])).collect();
    let order = catalog::album_order(album_id, &native_ids)
        .unwrap_or_else(|| native.iter().filter_map(|row| id(&row["id"])).collect());
    let known: HashSet<u64> = tracks.iter().filter_map(|t| t.id.parse().ok()).collect();
    let mut rows: HashMap<u64, Value> = HashMap::new();
    let mut fetch_ids = Vec::new();
    for &track_id in &order {
        if known.contains(&track_id) || rows.contains_key(&track_id) {
            continue;
        }
        let row = native
            .iter()
            .find(|row| id(&row["id"]) == Some(track_id))
            .map(|r| (*r).clone())
            .unwrap_or_else(|| json!({}));
        let Some(row) = catalog_row(track_id, row) else { continue; };
        if row["title"].as_str().is_none() {
            fetch_ids.push(track_id.to_string());
        }
        rows.insert(track_id, row);
    }
    if !fetch_ids.is_empty() {
        for mut remote in fetch(&fetch_ids) {
            if let Some(patch) = id(&remote["id"]).and_then(|i| rows.get_mut(&i)) {
                if let (Some(dst), Some(src)) = (remote.as_object_mut(), patch.as_object()) {
                    dst.extend(src.clone());
                    *patch = remote;
                }
            }
        }
    }
    if rows.is_empty() {
        return tracks;
    }
    let mut before: HashMap<Option<u64>, Vec<crate::api::Track>> = HashMap::new();
    let mut next = None;
    for (index, &track_id) in order.iter().enumerate().rev() {
        if known.contains(&track_id) {
            next = Some(track_id);
            continue;
        }
        let Some(mut row) = rows.remove(&track_id) else {
            continue;
        };
        if row["title"].as_str().is_none_or(str::is_empty) {
            continue;
        }
        if row["artists"].as_array().is_none_or(Vec::is_empty) {
            row["artists"] = album["artists"].clone();
        }
        if row["coverUri"].is_null() {
            row["coverUri"] = album["coverUri"].clone();
        }
        row["albums"] = json!([{"id": album_id, "title": album["title"], "year": album["year"], "trackPosition": {"index": index+1}}]);
        if let Some(track) = catalog_track(row) {
            before.entry(next).or_default().push(track);
        }
    }
    let mut restored =
        Vec::with_capacity(tracks.len() + before.values().map(Vec::len).sum::<usize>());
    let last_anchor = order.iter().rev().copied().find(|id| known.contains(id));
    let mut trailing = before.remove(&None).unwrap_or_default();
    for track in tracks {
        let id = track.id.parse::<u64>().ok();
        restored.extend(before.remove(&id).into_iter().flatten().rev());
        restored.push(track);
        if last_anchor.is_some() && id == last_anchor {
            restored.extend(trailing.drain(..).rev());
        }
    }
    restored.extend(trailing.into_iter().rev());
    restored
}

fn open(recording: &Recording, deadline: Instant, wanted: Weak<()>) -> Option<(Arc<Buf>, Decoder)> {
    static HTTP: OnceLock<Option<Client>> = OnceLock::new();
    let http = HTTP
        .get_or_init(|| {
            crate::http_tls::builder()
                .https_only(true)
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(8))
                .build()
                .ok()
        })
        .as_ref()?;
    let response = http.get(&recording.url).send().ok()?;
    if wanted.strong_count() == 0
        || Instant::now() >= deadline
        || response.status() != reqwest::StatusCode::OK
    {
        return None;
    }
    if response
        .content_length()
        .is_some_and(|len| len == 0 || len > crate::stream::REPLACEMENT_LIMIT)
    {
        return None;
    }
    let buf = Buf::download(response, Some(deadline)).ok()?;
    let mut decoder = Decoder::new(buf.reader()).ok()?;
    buf.finish_probe();
    decoder.use_duration_hint(recording.duration_ms);
    Some((buf, decoder))
}

fn first_ready<T: Send + 'static>(
    recordings: Vec<Recording>,
    budget: Duration,
    stagger: Duration,
    attempt: impl Fn(&Recording, Instant, Weak<()>) -> Option<T> + Copy + Send + 'static,
) -> Option<T> {
    let deadline = Instant::now() + budget;
    let wanted = Arc::new(());
    let (tx, rx) = mpsc::channel();
    let mut remaining = recordings.into_iter().peekable();
    let mut pending = 0;
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        if let Some(recording) = remaining.next() {
            let tx = tx.clone();
            let wanted = Arc::downgrade(&wanted);
            std::thread::spawn(move || {
                let _ = tx.send(attempt(&recording, deadline, wanted));
            });
            pending += 1;
        }
        if pending == 0 {
            return None;
        }
        let mut wait = deadline.saturating_duration_since(Instant::now());
        if remaining.peek().is_some() {
            wait = wait.min(stagger);
        }
        match rx.recv_timeout(wait) {
            Ok(Some(value)) => return Some(value),
            Ok(None) => pending -= 1,
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

pub(crate) fn has_recording(track: &str) -> bool {
    enabled() && !lookup(track).is_empty()
}

pub(crate) fn replacement_audio(track: &str, budget: Duration) -> Option<(Arc<Buf>, Decoder)> {
    let recordings = lookup(track);
    if recordings.is_empty() { return None; }
    first_ready(recordings, budget, Duration::from_millis(450), open)
}

pub(super) fn resolve(
    track: &str,
    allow_explicit: bool,
    budget: Duration,
    original: impl FnOnce() -> crate::api::Res<(Arc<Buf>, Decoder)>,
) -> crate::api::Res<(Arc<Buf>, Decoder)> {
    if allow_explicit {
        if let Some(audio) = replacement_audio(track, budget) {
            return Ok(audio);
        }
    }
    original()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn both_catalog_lyrics_formats_reach_the_player() {
        let plain = parse_lyrics_file("song.txt?v=1", b"first\r\n\r\nlast\n").unwrap();
        assert_eq!(plain.text, ["first", "", "last"]);
        assert!(plain.synced.is_empty());
        let timed =
            parse_lyrics_file("song.lrc?v=2", b"[00:01.00]first\n[00:02.30]second").unwrap();
        assert_eq!(timed.synced.len(), 2);
        assert_eq!(timed.synced[0].to, Some(2.3));
        assert!(parse_lyrics_file("song.txt", b"  \r\n").is_none());
        assert!(parse_lyrics_file("song.lrc", b"bad data").is_none());
    }

    #[test]
    fn album_restores_only_known_recordings_in_release_order() {
        let album = serde_json::json!({
            "id": 24720439, "title": "test", "artists": [],
            "volumes": [[
                {"id": 110945085, "title": "before"},
                {"id": 142464338, "title": "unavailable", "available": false},
                {"id": 110945087, "title": "after"},
                {"id": 42, "title": "extra"}
            ]]
        });
        let tracks = restore_album_with_mode(&album, true, |_| Vec::new());
        let index = tracks.iter().position(|t| t.id == "142464338").unwrap();
        assert_eq!(tracks[index].title, "лиза, настя");
        assert_eq!(tracks[index].album_id.as_deref(), Some("24720439"));
        assert!(tracks[index].explicit);
        assert!(tracks.iter().position(|t| t.title == "before").unwrap() < index);
        assert!(tracks.iter().position(|t| t.title == "after").unwrap() > index);
        assert_eq!(tracks.iter().filter(|t| t.id == "142464338").count(), 1);
        assert_eq!(tracks.last().unwrap().title, "extra");
        let off = restore_album_with_mode(&album, false, |_| panic!());
        assert_eq!(off.len(), 3);
    }

    #[test]
    #[ignore = "reads the public synchronized lyrics file"]
    fn public_anacondaz_lyrics_have_timestamps() {
        let track = crate::api::parse_track(
            &serde_json::json!({"id": "25319594", "title": "Мама, я люблю"}),
        )
        .unwrap();
        assert!(!track.lyrics && has_lyrics(&track));
        let result = crate::api::Api::new("").lyrics(&track).unwrap();
        assert!(result.synced.len() > 40);
        assert!((result.synced[0].from - 7.5).abs() < 0.01);
        let plain_track =
            crate::api::parse_track(&serde_json::json!({"id":"103807531","title":"fixture"}))
                .unwrap();
        let plain = crate::api::Api::new("").lyrics(&plain_track).unwrap();
        assert!(plain.text.len() > 30 && plain.synced.is_empty());
    }

    #[test]
    #[ignore = "queries public LRCLIB metadata"]
    fn public_lyrics_match_the_exact_edition() {
        let track = crate::api::parse_track(&serde_json::json!({
            "id": "0", "title": "Мама, Я Люблю", "artists": [{"id":"1","name":"Anacondaz"}],
            "albums": [{"id":"1","title":"Мама, Я Люблю"}], "durationMs":225000
        }))
        .unwrap();
        let result = crate::api::Api::new("").lyrics(&track).unwrap();
        assert_eq!(result.source, "LRCLIB");
        assert!(!result.synced.is_empty());
    }

    #[test]
    fn missing_disabled_and_timed_out_replacements_use_the_original() {
        for (track, allow, budget) in [
            ("0", true, Duration::from_secs(2)),
            ("25168291", false, Duration::from_secs(2)),
            ("25168291", true, Duration::ZERO),
        ] {
            let result = resolve(track, allow, budget, || Err("original".into()));
            assert_eq!(result.err().as_deref(), Some("original"));
        }
    }

    #[test]
    #[ignore = "streams public catalog recordings"]
    fn public_replacements_decode_and_seek() {
        use rodio::Source;
        for id in ["25168291", "38559822", "67570047"] {
            let started = Instant::now();
            let (buf, mut decoder) = resolve(id, true, Duration::from_secs(2), || {
                Err(format!("no replacement for {id}"))
            })
            .unwrap();
            let startup = started.elapsed();
            assert!(buf.replacement);
            assert_eq!(decoder.by_ref().take(2048).count(), 2048);
            decoder.try_seek(Duration::from_secs(2)).unwrap();
            assert!(decoder.by_ref().take(16384).any(|s| s.abs() > 0.0001));
            println!("{id}: first decoded frame in {startup:?}");
        }
    }

    #[test]
    fn a_bad_or_stalled_mirror_does_not_block_the_next() {
        let mirrors: Vec<_> = (0..3)
            .map(|id| Recording {
                url: id.to_string(),
                duration_ms: 0,
            })
            .collect();
        let answer = first_ready(
            mirrors.clone(),
            Duration::from_secs(1),
            Duration::from_millis(10),
            |r, _, wanted| {
                if r.url == "0" {
                    while wanted.strong_count() > 0 {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                (r.url == "2").then_some(2)
            },
        );
        assert_eq!(answer, Some(2));
        assert!(first_ready(
            mirrors,
            Duration::from_secs(1),
            Duration::from_millis(10),
            |_, _, _| None::<()>
        )
        .is_none());
    }
}
