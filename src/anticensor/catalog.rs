use crate::api::Res;
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

const SEED: &[u8] = include_bytes!("seed.json.zlib");
const MAX_MANIFEST: usize = 6 << 20;
const SOURCES: &[(&str, &str)] = &[
    ("fcensor-data/FkCensorData", "list_v2.json"),
    ("Hazzz895/FckCensorData", "list_v2.json"),
    ("gagayhhad-tech/ym-liberty-db", "list.json"),
    ("obamalolka-oss/FkCensor-Safari", "data/seed-catalog.json"),
];

#[derive(Clone, Debug)]
pub(super) struct Recording {
    pub url: String,
    pub duration_ms: u32,
}

#[derive(Default)]
struct Catalog {
    audio: HashMap<u64, Vec<Recording>>,
    tracks: HashMap<u64, Value>,
    albums: HashMap<u64, Vec<Vec<u64>>>,
    aliases: HashMap<u64, u64>,
}

#[derive(Deserialize)]
struct AlbumOrder {
    #[serde(default)]
    volumes: Vec<Vec<Value>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Entry {
    Id(u64),
    Link(String),
    Detail {
        id: Option<u64>,
        url: Option<Value>,
        #[serde(default, rename = "durationMs")]
        duration_ms: u32,
    },
}

impl Entry {
    fn parts(self) -> Res<(String, u32)> {
        match self {
            Self::Id(id) => Ok((id.to_string(), 0)),
            Self::Link(url) => Ok((url, 0)),
            Self::Detail {
                id,
                url,
                duration_ms,
            } => {
                let target = match url {
                    Some(Value::String(url)) => url,
                    Some(Value::Number(id)) => id.to_string(),
                    None => id.ok_or("нет ID записи")?.to_string(),
                    _ => return Err("нет адреса записи".into()),
                };
                Ok((target, duration_ms))
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Storage {
    url_template: String,
    #[serde(default)]
    track_ids: Vec<Entry>,
    #[serde(default)]
    tracks: BTreeMap<u64, Entry>,
}

#[derive(Deserialize)]
struct Source {
    #[serde(rename = "tracksStorages")]
    storages: Vec<Storage>,
    #[serde(default)]
    tracks: HashMap<u64, Value>,
    #[serde(default)]
    albums: HashMap<u64, AlbumOrder>,
}

#[derive(Deserialize)]
struct SafariSource {
    replacements: BTreeMap<u64, Entry>,
}

fn add(
    catalog: &mut Catalog,
    track: u64,
    target: &str,
    template: &str,
    duration_ms: u32,
) -> Res<()> {
    let url = if target.starts_with("https://") {
        target.to_owned()
    } else if template.contains("%%") && target.parse::<u64>().is_ok() {
        template.replace("%%", target)
    } else {
        return Err("неизвестный формат адреса записи".into());
    };
    let allowed = [
        "https://raw.githubusercontent.com/",
        "https://huggingface.co/",
    ];
    if !allowed.iter().any(|prefix| url.starts_with(prefix)) {
        return Err("неизвестное хранилище записей".into());
    }
    let mirrors = catalog.audio.entry(track).or_default();
    if let Some(existing) = mirrors.iter_mut().find(|r| r.url == url) {
        if existing.duration_ms == 0 {
            existing.duration_ms = duration_ms;
        }
    } else {
        mirrors.push(Recording { url, duration_ms });
    }
    Ok(())
}

fn add_source(catalog: &mut Catalog, index: usize, mut doc: Value) -> Res<()> {
    let parse_error = |e: serde_json::Error| e.to_string();
    let mut count = 0;
    match index {
        0 | 1 => {
            let sources: Vec<Source> = serde_json::from_value(
                doc.get_mut("sources")
                    .ok_or("неверный формат каталога")?
                    .take(),
            )
            .map_err(parse_error)?;
            for source in sources {
                for (id, patch) in source.tracks {
                    let fields = catalog
                        .tracks
                        .entry(id)
                        .or_insert_with(|| serde_json::json!({}));
                    if let (Some(dst), Some(src)) = (fields.as_object_mut(), patch.as_object()) {
                        for (key, value) in src {
                            dst.entry(key).or_insert_with(|| value.clone());
                        }
                    }
                }
                for (id, album) in source.albums {
                    let order = album
                        .volumes
                        .into_iter()
                        .flatten()
                        .filter_map(|row| {
                            let id = row.get("id")?;
                            id.as_u64().or_else(|| id.as_str()?.parse().ok())
                        })
                        .collect::<Vec<_>>();
                    if !order.is_empty() {
                        catalog.albums.entry(id).or_default().push(order);
                    }
                }
                for storage in source.storages {
                    let mut template = storage.url_template;
                    if !template.contains("://") {
                        template.insert_str(0, "https://");
                    }
                    for entry in storage.track_ids {
                        let (id, duration) = entry.parts()?;
                        add(
                            catalog,
                            id.parse().map_err(|_| "неверный ID")?,
                            &id,
                            &template,
                            duration,
                        )?;
                        count += 1;
                    }
                    for (id, entry) in storage.tracks {
                        let (target, duration) = entry.parts()?;
                        add(catalog, id, &target, &template, duration)?;
                        count += 1;
                    }
                }
            }
        }
        2 => {
            let tracks: BTreeMap<u64, String> = serde_json::from_value(
                doc.get_mut("tracks")
                    .ok_or("неверный формат каталога")?
                    .take(),
            )
            .map_err(parse_error)?;
            for (id, url) in tracks {
                add(catalog, id, &url, "", 0)?;
                count += 1;
            }
        }
        _ => {
            let sources: BTreeMap<String, SafariSource> = serde_json::from_value(
                doc.get_mut("sources")
                    .ok_or("неверный формат каталога")?
                    .take(),
            )
            .map_err(parse_error)?;
            for (id, entry) in sources.into_values().flat_map(|s| s.replacements) {
                let (url, duration) = entry.parts()?;
                add(catalog, id, &url, "", duration)?;
                count += 1;
            }
        }
    }
    if count == 0 {
        return Err(format!("пустой источник {}", SOURCES[index].0));
    }
    Ok(())
}

fn merge(documents: Vec<Value>) -> Res<Catalog> {
    if documents.len() != SOURCES.len() {
        return Err("неполный каталог".into());
    }
    let mut catalog = Catalog::default();
    for (index, doc) in documents.into_iter().enumerate() {
        add_source(&mut catalog, index, doc)?;
    }
    for variants in catalog.albums.values() {
        let first = &variants[0];
        for alternative in &variants[1..] {
            if first.len() != alternative.len() {
                continue;
            }
            for (&a, &b) in first.iter().zip(alternative) {
                if a == b {
                    continue;
                }
                let (Some(left), Some(right)) = (catalog.tracks.get(&a), catalog.tracks.get(&b))
                else {
                    continue;
                };
                if left["title"].as_str().is_some()
                    && left["title"] == right["title"]
                    && left["artists"]
                        .as_array()
                        .is_some_and(|artists| !artists.is_empty())
                    && left["artists"] == right["artists"]
                {
                    catalog.aliases.insert(a, b);
                    catalog.aliases.insert(b, a);
                }
            }
        }
    }
    Ok(catalog)
}

fn documents(bytes: &[u8]) -> Res<Vec<Value>> {
    let json = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(
        bytes,
        MAX_MANIFEST * SOURCES.len(),
    )
    .map_err(|_| "повреждён архив каталога")?;
    serde_json::from_slice(&json).map_err(|e| e.to_string())
}

fn unpack(bytes: &[u8]) -> Res<Catalog> {
    merge(documents(bytes)?)
}

fn active() -> &'static RwLock<Catalog> {
    static CATALOG: OnceLock<RwLock<Catalog>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let path = crate::config::cache_dir().join("anticensor-v1.zlib");
        let saved = std::fs::File::open(path).ok().and_then(|f| {
            let bytes = read_bounded(f, MAX_MANIFEST * SOURCES.len()).ok()?;
            unpack(&bytes).ok()
        });
        RwLock::new(saved.unwrap_or_else(|| unpack(SEED).expect("embedded track catalog")))
    })
}

impl Catalog {
    fn recordings(&self, id: u64) -> Option<&Vec<Recording>> {
        self.audio
            .get(&id)
            .or_else(|| self.audio.get(self.aliases.get(&id)?))
    }
}

pub(super) fn lookup(track: &str) -> Vec<Recording> {
    let id = track.split(':').next().and_then(|id| id.parse().ok());
    id.and_then(|id| active().read().unwrap().recordings(id).cloned())
        .unwrap_or_default()
}

pub(crate) fn count() -> usize {
    active().read().unwrap().audio.len()
}

pub(super) fn lyrics_url(track: &str) -> Option<String> {
    let id = track.split(':').next()?.parse().ok()?;
    let catalog = active().read().unwrap();
    let raw = [Some(&id), catalog.aliases.get(&id)]
        .into_iter()
        .flatten()
        .find_map(|key| {
            catalog
                .tracks
                .get(key)?
                .pointer("/__fckCensor/lyrics")?
                .as_str()
        })?;
    let path = raw.strip_prefix("https://").unwrap_or(raw);
    path.starts_with("raw.githubusercontent.com/")
        .then(|| format!("https://{path}"))
}

pub(super) fn album_order(id: u64, native: &std::collections::HashSet<u64>) -> Option<Vec<u64>> {
    let catalog = active().read().unwrap();
    let orders = catalog.albums.get(&id)?;
    let mut order = Vec::new();
    for variant in orders {
        let mut next = None;
        for &track in variant.iter().rev() {
            let alias = catalog.aliases.get(&track).copied();
            let id = alias
                .filter(|i| native.contains(i) && !native.contains(&track))
                .unwrap_or(track);
            if let Some(at) = order.iter().position(|&i| i == id || Some(i) == alias) {
                next = Some(at);
            } else {
                let at = next.unwrap_or(order.len());
                order.insert(at, id);
                next = Some(at);
            }
        }
    }
    Some(order)
}

pub(super) fn album_patch(id: u64) -> Option<(Value, u32)> {
    let catalog = active().read().unwrap();
    let audio = catalog.recordings(id)?;
    let duration = audio
        .iter()
        .map(|r| r.duration_ms)
        .find(|d| *d > 0)
        .unwrap_or(0);
    Some((
        catalog.tracks.get(&id).cloned().unwrap_or_default(),
        duration,
    ))
}

pub(super) fn read_bounded(reader: impl Read, max: usize) -> Res<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > max {
        return Err("слишком большой каталог".into());
    }
    Ok(bytes)
}

fn download() -> Res<Vec<Res<Value>>> {
    let http = Client::builder()
        .https_only(true)
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|e| e.to_string())?;
    std::thread::scope(|scope| {
        let requests: Vec<_> = SOURCES
            .iter()
            .map(|(repo, path)| {
                let http = &http;
                scope.spawn(move || {
                    let url = format!("https://raw.githubusercontent.com/{repo}/HEAD/{path}");
                    let response = http
                        .get(url)
                        .send()
                        .and_then(|r| r.error_for_status())
                        .map_err(|e| format!("{repo}: {e}"))?;
                    serde_json::from_slice(&read_bounded(response, MAX_MANIFEST)?)
                        .map_err(|e| format!("{repo}: {e}"))
                })
            })
            .collect();
        Ok(requests
            .into_iter()
            .map(|r| r.join().unwrap_or_else(|_| Err("загрузка прервана".into())))
            .collect())
    })
}

fn update(results: Vec<Res<Value>>, path: &Path) -> Res<Catalog> {
    if results.len() != SOURCES.len() {
        return Err("неполный каталог".into());
    }
    let results = if results.iter().all(Result::is_ok) {
        let docs = results.into_iter().collect::<Res<Vec<_>>>()?;
        let json = serde_json::to_vec(&docs).map_err(|e| e.to_string())?;
        match merge(docs) {
            Ok(catalog) => return persist(catalog, &json, path),
            Err(_) => serde_json::from_slice::<Vec<Value>>(&json)
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(Ok)
                .collect(),
        }
    } else {
        results
    };
    let mut cached = std::fs::File::open(path)
        .ok()
        .and_then(|f| read_bounded(f, MAX_MANIFEST * SOURCES.len()).ok())
        .and_then(|bytes| documents(&bytes).ok())
        .filter(|docs| docs.len() == SOURCES.len());
    let mut seed = None;
    let mut fresh = 0;
    let mut next = Vec::with_capacity(SOURCES.len());
    for (index, result) in results.into_iter().enumerate() {
        let checked = result.and_then(|doc| {
            add_source(&mut Catalog::default(), index, doc.clone())?;
            Ok(doc)
        });
        let doc = match checked {
            Ok(doc) => {
                fresh += 1;
                doc
            }
            Err(error) => {
                crate::config::log(format!("{}: {error}", SOURCES[index].0));
                if let Some(doc) = cached
                    .as_mut()
                    .map(|docs| docs[index].take())
                    .filter(|doc| add_source(&mut Catalog::default(), index, doc.clone()).is_ok())
                {
                    doc
                } else {
                    seed.get_or_insert_with(|| documents(SEED).expect("embedded track catalog"))
                        [index]
                        .take()
                }
            }
        };
        next.push(doc);
    }
    if fresh == 0 {
        return Err("ни один источник не обновился".into());
    }
    save(next, path)
}

fn save(documents: Vec<Value>, path: &Path) -> Res<Catalog> {
    let json = serde_json::to_vec(&documents).map_err(|e| e.to_string())?;
    persist(merge(documents)?, &json, path)
}

fn persist(catalog: Catalog, json: &[u8], path: &Path) -> Res<Catalog> {
    let dir = path.parent().ok_or("нет папки каталога")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(json, 5);
    if std::fs::File::open(path)
        .ok()
        .and_then(|f| read_bounded(f, compressed.len()).ok())
        .as_ref()
        == Some(&compressed)
    {
        return Ok(catalog);
    }
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    file.write_all(&compressed).map_err(|e| e.to_string())?;
    file.as_file().sync_all().map_err(|e| e.to_string())?;
    file.persist(path).map_err(|e| e.to_string())?;
    Ok(catalog)
}

pub(crate) fn refresh() -> Res<usize> {
    let active = active();
    let catalog = update(
        download()?,
        &crate::config::cache_dir().join("anticensor-v1.zlib"),
    )?;
    let count = catalog.audio.len();
    *active.write().unwrap() = catalog;
    super::invalidate();
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn partial_updates_keep_good_sources_and_skip_identical_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalog");
        let mut docs = documents(SEED).unwrap();
        docs[2]["tracks"]["999900001"] =
            serde_json::json!("https://raw.githubusercontent.com/test/test/main/song.mp3");
        save(docs, &path).unwrap();
        let original = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        original
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1700000000))
            .unwrap();
        let modified = original.metadata().unwrap().modified().unwrap();
        drop(original);
        let mut results: Vec<_> = documents(SEED).unwrap().into_iter().map(Ok).collect();
        results[1] = Err("offline".into());
        results[2] = Ok(serde_json::json!({"tracks":{}}));
        let catalog = update(results, &path).unwrap();
        assert!(catalog.audio.contains_key(&999900001));
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            modified
        );
        assert!(update(vec![Err("offline".into()); SOURCES.len()], &path).is_err());
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            modified
        );
        let mut results: Vec<_> = documents(SEED).unwrap().into_iter().map(Ok).collect();
        results[0] = Err("offline".into());
        results[2].as_mut().unwrap()["tracks"]["999900002"] =
            serde_json::json!("https://raw.githubusercontent.com/test/test/main/song2.mp3");
        assert!(update(results, &path)
            .unwrap()
            .audio
            .contains_key(&999900002));
    }

    #[test]
    fn seed_matches_four_source_snapshot() {
        let catalog = unpack(SEED).unwrap();
        assert!(catalog.tracks[&25319594]
            .pointer("/__fckCensor/lyrics")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("/25319594.lrc"));
        assert!(catalog.albums[&24720439]
            .iter()
            .flatten()
            .any(|id| *id == 142464338));
        assert_eq!(catalog.aliases[&142464338], 600000001000045);
        assert_eq!(catalog.audio.len(), 2619);
        assert_eq!(catalog.audio.values().map(Vec::len).sum::<usize>(), 4768);
        for mirrors in catalog.audio.values() {
            assert_eq!(
                mirrors.iter().map(|r| &r.url).collect::<HashSet<_>>().len(),
                mirrors.len()
            );
        }
        assert!(catalog.audio[&149360077]
            .iter()
            .any(|r| r.url.ends_with("/149665384")));
        assert!(catalog.audio.contains_key(&600000001000000));
    }

    #[test]
    #[ignore = "fetches the four public manifests"]
    fn refresh_roundtrip_preserves_last_good_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalog");
        let results = download().unwrap();
        assert!(results.iter().all(Result::is_ok));
        let fresh = update(results, &path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(unpack(&bytes).unwrap().audio.len(), fresh.audio.len());
        assert!(save(vec![], &path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        println!("{} unique track IDs", fresh.audio.len());
    }
}
