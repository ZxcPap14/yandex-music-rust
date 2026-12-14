use super::*;
use slint::{ModelNotify, ModelTracker};
use std::collections::{BTreeMap, HashSet};

#[derive(Default)]
struct Rows {
    tracks: Arc<[Track]>,
    search: Vec<String>,
    view: Option<Vec<usize>>,
    cache: BTreeMap<usize, TrackItem>,
}

impl Rows {
    fn index(&self, row: usize) -> Option<usize> {
        match &self.view {
            Some(view) => view.get(row).copied(),
            None => (row < self.tracks.len()).then_some(row),
        }
    }

    fn filter(&mut self, text: &str) {
        let q = text.to_lowercase();
        self.view = if q.is_empty() {
            None
        } else {
            if self.search.is_empty() {
                self.search = self
                    .tracks
                    .iter()
                    .map(|t| format!("{}\n{}", t.title, t.artists).to_lowercase())
                    .collect();
            }
            Some(
                self.search
                    .iter()
                    .enumerate()
                    .filter_map(|(i, s)| s.contains(&q).then_some(i))
                    .collect(),
            )
        };
    }
}

pub(super) struct TrackRows {
    player: Player,
    rows: RefCell<Rows>,
    notify: ModelNotify,
}

impl TrackRows {
    pub fn new(player: Player) -> Self {
        Self {
            player,
            rows: RefCell::default(),
            notify: ModelNotify::default(),
        }
    }

    pub fn replace(&self, tracks: Arc<[Track]>) {
        *self.rows.borrow_mut() = Rows {
            tracks,
            ..Default::default()
        };
    }

    pub fn clear(&self) {
        self.replace(Arc::default());
        self.notify.reset();
    }

    pub fn set_query(&self, text: &str) {
        self.rows.borrow_mut().filter(text);
        self.notify.reset();
    }

    pub fn index(&self, row: usize) -> Option<usize> {
        self.rows.borrow().index(row)
    }

    pub fn position(&self, id: &str) -> Option<usize> {
        let rows = self.rows.borrow();
        match &rows.view {
            Some(view) => view.iter().position(|&i| rows.tracks[i].id == id),
            None => rows.tracks.iter().position(|t| t.id == id),
        }
    }

    pub fn update_likes(&self, likes: &HashSet<String>) {
        let mut rows = self.rows.borrow_mut();
        let mut changed = Vec::new();
        for (&idx, item) in &mut rows.cache {
            let liked = likes.contains(item.id.as_str());
            if item.liked != liked {
                item.liked = liked;
                changed.push(idx);
            }
        }
        if let Some(view) = &rows.view {
            changed = changed
                .into_iter()
                .filter_map(|i| view.binary_search(&i).ok())
                .collect();
        }
        drop(rows);
        for i in changed {
            self.notify.row_changed(i);
        }
    }
}

impl Model for TrackRows {
    type Data = TrackItem;

    fn row_count(&self) -> usize {
        let rows = self.rows.borrow();
        rows.view.as_ref().map_or(rows.tracks.len(), Vec::len)
    }

    fn row_data(&self, row: usize) -> Option<TrackItem> {
        let mut rows = self.rows.borrow_mut();
        let idx = rows.index(row)?;
        if let Some(item) = rows.cache.get(&idx) {
            return Some(item.clone());
        }
        let item = Ctx::make_track_item(&self.player, &rows.tracks[idx]);
        if rows.cache.len() >= 128 {
            let first = *rows.cache.first_key_value()?.0;
            let last = *rows.cache.last_key_value()?.0;
            if first.abs_diff(idx) > last.abs_diff(idx) {
                rows.cache.pop_first();
            } else {
                rows.cache.pop_last();
            }
        }
        rows.cache.insert(idx, item.clone());
        Some(item)
    }

    fn set_row_data(&self, row: usize, item: TrackItem) {
        if let Some(idx) = self.index(row) {
            self.rows.borrow_mut().cache.insert(idx, item);
            self.notify.row_changed(row);
        }
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

#[test]
fn filter_keeps_original_indices_and_reuses_the_normalized_index() {
    let tracks = ["Север", "Юг", "Северный ветер"]
        .into_iter()
        .enumerate()
        .map(|(i, title)| {
            crate::api::parse_track(
                &serde_json::json!({"id":i,"title":title,"artists":[{"name":"Артист"}]}),
            )
            .unwrap()
        })
        .collect();
    let mut rows = Rows {
        tracks,
        ..Default::default()
    };
    rows.filter("СеВеР");
    assert_eq!(rows.index(1), Some(2));
    let index = rows.search.as_ptr();
    rows.filter("АРТИСТ");
    assert_eq!(rows.index(1), Some(1));
    assert_eq!(index, rows.search.as_ptr());
    rows.filter("never");
    assert_eq!(rows.index(0), None);
    rows.filter("");
    assert_eq!(rows.index(2), Some(2));
}
