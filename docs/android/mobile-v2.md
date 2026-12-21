# Mobile v2 + in-app updates — implementation spec

Working document for the mobile rework (service-centric pages like desktop) and in-app updates
(desktop + Android). All UI strings are Russian. Files are under `D:\ai test\yandex-music-rust`.

## Hard rules

- Builds run only on the NUC (orchestrator does it). Subagents: write code carefully, do not run cargo.
- Slint 1.18 rules: no global assignment (`T.x: ...` invalid — assign from Rust or make it `out property` derived);
  `image-fit: ImageFit.cover`; `vertical-alignment: TextVerticalAlignment.bottom`; `edited`/`accepted` handlers take no args;
  `visible:` only on children of non-layout containers (inside layouts use `if cond : Elem {}`); `y:` honored inside HorizontalLayout;
  components declared before use; `image` is not Send — Rust sends `SharedPixelBuffer<Rgba8Pixel>`.
  Root `in-out property` gets Rust setters/getters automatically.
- Service ids everywhere: `0` = Яндекс, `1` = SoundCloud, `2` = YouTube Music, `3` = ВКонтакте.
- Accent color per service: Яндекс `#ffdb4d`, SC `#ff5500`, YT `#ff0000`, VK `#0077ff` (Slint derived property).
- Covers: raw Yandex URIs go through `crate::api::pic(uri, px)`. LRU cache 48 MB already in `gui_mobile.rs` (`CoverCache`),
  send events only from background threads; never touch `slint::Image` off the UI thread.
- No screenshots/builds from subagents; the orchestrator builds and checks on emulator.

## 1. Navigation model (mobile)

Root state in `AppWindow`: `service` (0..3) and `tab` (0..3), plus overlay bools.

Bottom nav tabs (same for all services):

- `tab 0` — «Главная»: content depends on `service`:
  - service 0 (Яндекс): wave wheel (existing `wheel`, `wheel-center`, `wave-*`, `status-text`, plate, play, like, wave-mode pill with X). Wheel must be **draggable by finger** (PointerEvent down/move/up on the wheel area; offset follows the finger; snap to nearest card on release; send `wheel-changed(int)` to Rust so the plate/wheel-center stays in sync; tap on a card still emits `play-wheel(idx)`; dragging more than ~12px suppresses the click).
  - service 1 (SC): header «SoundCloud», block «Моя волна» (card with `IconWave`, title `root.sc-wave-title` = "Моя волна", desc «Треки SoundCloud, похожие на ваши лайки», button → callback `sc-wave-play()`), then genre chips from `home-chips: [string]` (callback `home-chip-clicked(int)`), then list of `home-rows: [MRow]` (recent/likes) if non-empty.
  - service 2 (YT): header «YouTube Music», horizontal/grid `home-cards: [MCard]` (playlists from YT home) → `home-card-clicked(int)`; if empty show hint from `home-sub`.
  - service 3 (VK): header «VK Музыка», `home-title` + list `home-rows: [MRow]` («Моя музыка») with play button (`home-play()`), rows → `home-row-clicked(int)`, like → `home-row-like(int)`, artist → `home-row-artist(int)`.
- `tab 1` — «Поиск»: full page with search field (FocusScope, autofocus when tab becomes 1), service switcher chip in header, `search-tabs: [string]` row of chips (`search-tab` selected, `search-tab-clicked(int)`), and results:
  - tracks: `search-rows: [MRow]` (`search-row-clicked`, `search-row-like`, `search-row-artist`)
  - non-track tabs (artists/albums/playlists): `search-cards: [MCard]` grid (`search-card-clicked`), `search-cards-round: bool` for round artist covers.
  - `search-status` text when empty/loading; `search-busy: bool`.
- `tab 2` — «Коллекция»: header «Коллекция». Scrollable vertical content:
  - likes card (`coll-likes-cover`, `coll-likes-title` = "Мне нравится", `coll-likes-sub`) → `coll-likes-clicked()`
  - if `coll-artists-open` and `coll-artists` non-empty: section title «Любимые исполнители» + horizontal row of round `MCard` (`coll-artist-clicked(int)`)
  - if `coll-cards` non-empty: section title `coll-cards-title` + 2-column grid of `MCard` (`coll-card-clicked(int)`)
  - if nothing yet and `cards-busy`: centered "Загрузка…" / error from `page-error`.
  - If service not logged in and requires login (VK/SC): show login block inside tab 2 as before (`vk-login`/`sc-login` flows stay on profile too).
- `tab 3` — «Профиль»: account header (avatar circle with first letter / `account-name` / `account-sub`), login buttons when not logged in (Yandex `login-open`, VK `vk-login`/`vk-open`/`vk-code-submit`, SC `sc-login`/`sc-open`/`sc-paste`/`sc-url-submit`), settings rows: `SettingRow` «Антицензор» (`toggle-anticensor`), «Explicit-треки» (`toggle-explicit`), «Сервисы» toggles for the 4 services (`toggle-service(int)`), updates block (see §5), «Выйти» (`logout`, only when logged in for current service).

Service switcher: a pill button in the header of EVERY root tab (left side, before the title): colored dot in the service accent + short name
(`Яндекс`, `SoundCloud`, `YouTube`, `ВК`) + chevron. Tapping sets `sheet-open` (callback `sheet-toggle()`).
Bottom sheet (`sheet-open`): title «Сервис», 4 rows (only enabled services; disabled ones dimmed with «выключен»), each row: colored dot/logo,
name (`Яндекс Музыка`, `SoundCloud`, `YouTube Music`, `VK Музыка`), login status subtitle (`logged-in`/`vk-logged-in`/`sc-logged-in`/`yt-logged-in` →
account name or «Войти»), check mark for current. Row tap → `service-picked(svc)`; scrim tap → `sheet-close()`.
When a service is not logged in and user has no access, the page shows login CTA (existing login blocks).

Overlays (stacking order bottom → top — z-order is the DOM order inside the root Rectangle):
`pages` (only ONE visible: computed from `tab`/`service`, no `|| service != 0` hacks) → `MiniPlayer` (always on top of pages, never inside them) →
`nav bar` → `sub` → `artist` → `search` is a tab (no overlay) → `player` → `lyrics` (inside player as a panel/full cover overlay) → `sheet` → `toast`.

MiniPlayer visibility: `has-track && !player-open` (and not hidden by sub/artist/sheet? It should stay above sub/artist pages too, below player).
It sits above `nav bar`; `page-bottom = nav-height + (has-track ? 84px : 16px)`.

### Sub page (playlist / album / likes / history)

Props: `sub-open`, `sub-title`, `sub-subtitle`, `sub-cover` (image), `sub-round`, `sub-rows: [MRow]`, `sub-busy`, `sub-playing`.
Callbacks: `close-sub()`, `sub-play()`, `sub-row-clicked(int)`, `sub-row-like(int)`, `sub-row-artist(int)`.
Layout as now: top bar with back + title, big cover, title/subtitle, round yellow Play button, rows. Add a «Волна» button only for Yandex (`sub-can-wave: bool`, `sub-wave()`).

### Artist page (new)

Props: `artist-open`, `artist-name`, `artist-sub`, `artist-cover` (image), `artist-round: bool` (true for Yandex/SC/VK round avatars; YT may be square),
`artist-busy`, `artist-rows: [MRow]` (popular tracks), `artist-cards: [MCard]`, `artist-cards-title: string`, `artist-can-wave: bool`, `artist-can-play: bool`.
Callbacks: `close-artist()`, `artist-play()`, `artist-wave()`, `artist-row-clicked(int)`, `artist-row-like(int)`, `artist-row-artist(int)`, `artist-card-clicked(int)`.
Layout: top bar back + «Исполнитель», centered round cover, large name, sub (listeners/track count), buttons row: «Слушать» (primary, if can-play) and «Волна» (outline, if can-wave),
then cards grid (`artist-cards-title`), then «Популярные треки» + rows.

### Player page (existing, extend)

Existing props stay. Gestures on player:

- vertical drag on the whole player (except seek bar area): header/cover follow finger when dragging down; release past 90px or velocity → `close-player()` (with slide-down animation via `y` property/animate).
- horizontal drag on cover (`cover` area): left → `next()`, right → `prev()`; threshold 80px; small translate animation.
  Player buttons: add «…» (`IconMore`) → toggles `more-open` menu sheet with actions: «Волна по треку» (`track-wave()`, only if `has-track-wave`), «К исполнителю» (`track-artist-clicked()`), «Текст песни» (`lyrics-toggle()`), maybe «К альбому» skip.
  And a «Текст» button (icon `IconText`) near the title → `lyrics-toggle()`.
  Lyrics overlay (inside player, covers the whole player content; props):
  `lyrics-open`, `lyrics-busy`, `lyrics-lines: [string]`, `lyrics-current: int` (index of highlighted line, -1 if plain text), `lyrics-source: string`, `lyrics-error: string`.
  Callbacks: `lyrics-close()`, `lyrics-line-clicked(int)`? (not needed).
  Layout: dark background, top bar «Текст песни» + close X, lines list centered, highlighted current line (white, bold, 20px) vs others (dim 16px), auto-scroll via `lyrics-current` (property change animates y / or ScrollView + viewport), source text at bottom.
  Rust: `lyrics-toggle` opens overlay; if no cached lyrics for current track → fetch in background (`Api::lyrics` for Yandex, `anticensor::public_lyrics` for SC/VK, `yt::caption_lyrics` for YT) → send `Event::Lyrics`. For synced lines: `lyrics-lines` = texts, `lyrics-current` computed each tick from player position (binary search of `from..to`). For plain text: `lyrics-current = -1`.

### Track artist links

Everywhere a track is shown, tapping the artist name opens the Artist page:

- rows: callback `row-artist(int)` / `sub-row-artist(int)` / `search-row-artist(int)` / `home-row-artist(int)` / `artist-row-artist(int)` — Slint TouchArea over the subtitle text (only the artist name area; don't steal the whole row). Simplest: put a TouchArea over the second line of `TrackLine` (only when `artist-clickable` is true? always emit).
- mini player: tapping the artist line → `track-artist-clicked()` (instead of opening player). Cover/title still open player.
- player: tapping artists text → `track-artist-clicked()`.

### Home tab details per service

- Yandex: wave wheel (see above). Keep existing look: «Моя волна» title in accent (or mode pill when `wave-mode`), search icon removed from header (search is tab 1 now) — header has service chip + title. Tap on the plate → `open-player()`.
  Wave header layout: single `HorizontalLayout` row: service chip (left) + centered title or mode pill (filled max width) — no absolute positioning that can overlap.
  Track plate: centered VerticalLayout: big artist/title text (auto-shrink: font 40px, if preferred-width > available use smaller; use `Text` with `horizontal-alignment: center`, `wrap: no-wrap`, `overflow: elide`), cover, pill with track + explicit badge, buttons play / like. Fix current absolute `x:` offsets.
- SC: wave card + genre chips + `home-rows` (likes, title «Мне нравится»).
- YT: grid `home-cards` (2 columns, `CardTile`-like), fetched from `yt::home_sections()` flattened first shelves, plus `home-rows` empty.
- VK: `home-rows` from `vk::my_music()`, header with play.

### Collection tab details per service (Rust fills)

- Я: likes card + liked artists (round, `Api::liked_artists(uid)`) + playlists (`Api::playlists(uid)`) + albums (`Api::collection(uid)`/liked albums) — titles: «Любимые исполнители», «Мои плейлисты».
- SC: likes card + playlists (`sc::me()` → `user_playlists(id)`; if guest → local likes / empty), title «Плейлисты».
- YT: likes card + `yt::library_lists()` / `yt::home_lists()` cards, title «Плейлисты».
- VK: likes card + `vk::playlists()`, title «Плейлисты».
  Card click: playlist/album → sub page (`start_sub_*`); artist → artist page.

### Search tab details per service (Rust)

- Yandex tabs: `["Треки","Исполнители","Альбомы","Плейлисты"]`; `Api::search(text, kind)` with kind: tracks → "all" (use `.tracks`), artist → "artist" (`.artists`), album → "album" (`.albums`), playlist → "playlist" (`.playlists`). Own tracks read from `search` field? `Api::search` returns `Search` — check existing desktop mapping (`src/gui.rs` search handling) and reuse.
- SC tabs: `["Треки","Плейлисты","Исполнители"]`; `sc::search`, `sc::search_playlists`, `sc::search_users`.
- YT tabs: `["Треки","Плейлисты"]`; `yt::search`, `yt::browse_playlist`? (search playlists: check `yt.rs` for playlist search; if missing, only tracks).
- VK tabs: `["Треки","Плейлисты"]`; `vk::search`, `vk::playlists()` filtered by query (VK API search.playlists? if no API, filter own playlists by title).
  Debounce 350 ms (`search-submitted(query)` from Slint on `edited`), generation counter `search_gen`.
  Clear results when leaving tab 1 / service changes. On switching search tab → re-run last query.

## 2. Root AppWindow properties (final list)

Keep names from current `ui/mobile/app.slint` where not listed below as changed. Changes/additions:

```
// auth / services
in-out property <bool> yt-logged-in: false;
in-out property <int> service: 0;            // 0 Я, 1 SC, 2 YT, 3 VK
in-out property <bool> sheet-open: false;
// tabs
in-out property <int> tab: 0;                // 0 Главная, 1 Поиск, 2 Коллекция, 3 Профиль
// search (was overlay; now tab 1)
in-out property <string> search-query: "";
in-out property <string> search-status: "";
in-out property <bool> search-busy: false;
in-out property <[string]> search-tabs: [];
in-out property <int> search-tab: 0;
in-out property <[MRow]> search-rows: [];
in-out property <[MCard]> search-cards: [];
in-out property <bool> search-cards-round: false;
// home
in-out property <[MRow]> home-rows: [];
in-out property <[MCard]> home-cards: [];
in-out property <string> home-title: "";
in-out property <string> home-sub: "";
in-out property <[string]> home-chips: [];
in-out property <string> sc-wave-title: "Моя волна";
// collection
in-out property <string> coll-likes-title: "Мне нравится";
in-out property <string> coll-likes-sub: "";
in-out property <image> coll-likes-cover;
in-out property <[MCard]> coll-artists: [];
in-out property <bool> coll-artists-open: false;
in-out property <string> coll-artists-title: "Любимые исполнители";
in-out property <[MCard]> coll-cards: [];
in-out property <string> coll-cards-title: "Плейлисты";
// sub
in-out property <bool> sub-can-wave: false;
// artist
in-out property <bool> artist-open: false;
in-out property <string> artist-name: "";
in-out property <string> artist-sub: "";
in-out property <image> artist-cover;
in-out property <bool> artist-round: true;
in-out property <bool> artist-busy: false;
in-out property <[MRow]> artist-rows: [];
in-out property <[MCard]> artist-cards: [];
in-out property <string> artist-cards-title: "";
in-out property <bool> artist-can-wave: false;
in-out property <bool> artist-can-play: false;
// player extras
in-out property <bool> more-open: false;
in-out property <bool> lyrics-open: false;
in-out property <bool> lyrics-busy: false;
in-out property <[string]> lyrics-lines: [];
in-out property <int> lyrics-current: -1;
in-out property <string> lyrics-source: "";
in-out property <string> lyrics-error: "";
// updates
in-out property <string> app-version: "";
in-out property <int> update-state: 0;       // 0 idle, 1 checking, 2 latest, 3 available, 4 downloading, 5 installing, 6 error
in-out property <string> update-version: "";
in-out property <string> update-message: "";
in-out property <float> update-progress: 0.0;
in-out property <bool> check-updates: true;
```

Root callbacks (final):

```
login-open(), login-copy(), sheet-toggle(), sheet-close(), service-picked(int), tab-clicked(int),
play-wave(), play-wheel(int), wheel-changed(int),
sc-wave-play(), home-chip-clicked(int), home-card-clicked(int), home-row-clicked(int), home-row-like(int), home-row-artist(int), home-play(),
coll-likes-clicked(), coll-artist-clicked(int), coll-card-clicked(int),
search-submitted(string), search-tab-clicked(int), search-row-clicked(int), search-row-like(int), search-row-artist(int), search-card-clicked(int),
open-player(), close-player(), play-pause(), next(), prev(), like(), dislike(), seek(float), toggle-repeat(), toggle-shuffle(), track-wave(),
track-artist-clicked(), more-toggle(), more-close(), lyrics-toggle(), lyrics-close(),
row-clicked(int), row-like(int), row-artist(int),
card-clicked(int),
close-sub(), sub-play(), sub-wave(), sub-row-clicked(int), sub-row-like(int), sub-row-artist(int),
close-artist(), artist-play(), artist-wave(), artist-row-clicked(int), artist-row-like(int), artist-row-artist(int), artist-card-clicked(int),
vk-login(), vk-open(), vk-code-submit(string), sc-login(), sc-open(), sc-paste(), sc-url-submit(string),
toggle-anticensor(), toggle-explicit(), toggle-service(int), logout(),
check-updates-now(), update-install(), toggle-check-updates(),
close-search(), open-search()   // keep as no-op/alias (open-search → tab-clicked(1)) or remove if unused in Rust; see Rust notes
```

(`play-wave()` = reset wave to «Моя волна» from the mode pill X.)

## 3. Rust side (`src/gui_mobile.rs`)

State additions (keep existing cover cache, Dirty, Cache, bg worker, row flags):

- `tab: i32`, `sheet_open: bool`
- per-service loaded flags: `home_loaded: [bool; 4]`, `home_loading: [bool; 4]`, `home_service_loaded: i32` (or `loaded_for(tab)`), `coll_loaded: [bool; 4]`, `coll_service: i32`, `coll_gen: u64`, `home_gen: u64`.
- `artist: Option<ArtistData>` with `service`, `id`, `name`, `tracks: Vec<Track>`, `cards: Vec<(CardLike)>`, `gen: u64`.
- `lyrics: Option<LyricsData>` { track_id, lines: Vec<String>, synced: Vec<(f32, f32)>, plain: bool, source, gen }.
- `search_tab: i32`, `search_kind` results, `search_query_last: String`.
- `update` fields: `update_state: i32`, `update_version: String`, `update_msg: String`, `update_release: Option<crate::update::Release>`, `update_gen`.
- Config: `check_updates: bool` (default true) — check `src/config.rs` for existing field or persistence file (`sc.json` via crate::sc? look how `anticensor`/`allow_explicit` are stored in `gui_mobile.rs`).

Events to add: `Artist { gen, res }`, `Lyrics { gen, res }`, `SearchResults { gen, tab, res }` (or keep per-tab generic `SearchData`), `Home { gen, service, res }` (enum payload per service or pre-shaped models), `Coll { gen, service, res }`, `UpdateChecked { gen, res }`, `UpdateProgress { gen, done, total }`, `UpdateReady { gen, res: Result<String,String> }` (path or error).

Key functions:

- `load_tab(ui, st, tx)` — when `tab` changes or service changes: ensure data for current (service, tab):
  - tab 0: service 0 → `Api::wheel()` if `st.wheel.is_empty()` (existing event `Wheel`); service 1 → `sc::wave_tracks(None)`? No: SC home shows chips + likes; fetch likes via `sc::liked_tracks` fallback `sc::local_likes`, and on `sc-wave-play` start a SC wave (see below); service 2 → `yt::home_sections()` flatten into cards; service 3 → `vk::my_music()`.
  - tab 1: nothing (search on typing).
  - tab 2: per service collection (see above), using `Api::liked_artists`, `Api::playlists`, `Api::collection`, `sc::me`, `sc::user_playlists`, `vk::playlists`, `yt::library_lists`, `yt::home_lists`.
  - tab 3: profile from cache (`sync_player` handles account).
- `switch_service(ui, st, tx, svc)`: no full reset of everything; set `st.service`, `st.rows_service/cards_*` etc. reset per-service transient output (`search` cleared, `artist/sub` closed, `home_*` models replaced when data arrives), `ui.set_service(svc)`, `ui.set_sheet_open(false)`, `ui.set_tab(0)`, `st.tab = 0`, `load_tab`.
  Set `crate::sc::set_last_service(svc)`.
- `tab_clicked(idx)`: `st.tab = idx`; `ui.set_tab(idx)`; load_tab; if idx == 1 → `ui.invoke_search_focus()` (add `invoke_refocus`-style FocusScope callback on the search page, or autofocus on `tab == 1`).
- `open_artist(service, id, name)`: set `artist-open`, busy, `Artist` event background call:
  - Yandex: `Api::artist_full(id)` → name, cover (`pic(cover, 520)`), sub `"{listeners} слушателей"` or count, tracks = `popular` (+ artist_tracks if popular short?), cards = studio+albums (cover `pic(c.cover, 320)` → MCard via cover_for), cards_title «Альбомы», can-wave = true, can-play = !tracks.is_empty().
  - SC: `sc::user(id)` + `sc::user_tracks(id)` → name, avatar cover (raw URL → `cover_for` directly, no `pic`), tracks, cards = `sc::user_playlists(id)` (already in sc::ScArtist desktop flow — inspect `src/gui/sc_ui.rs` around `Page::ScArtist` for exact calls), can-wave = false.
  - YT: `yt::artist(id)` → YtList { title, subtitle, cover, tracks }, cover URL direct, can-wave = false.
  - VK: new backend `vk::artist(id_or_name)` → (name, photo URL, Vec<Track>) — see §4; can-wave = false.
  - Artist row click → play list of artist tracks from index (`Source::List { kind: ListKind::Artist, id, title }` with list = tracks). Row like → existing like flow. Artist card click → album/playlist → sub.
- `open_artist_by_track(t, service)`: pick id from `Track` (check `Track` fields: `artist_ids`/`artist_id`? inspect `src/api.rs` `Track` struct; for VK/SC/YT use track's artist name/id fields).
- `sub_*` as now, plus `sub-can-wave` for Yandex lists, `start_sub_album` for all services where card has album/playlist id (Yandex album, YT browseId, SC playlist id, VK playlist).
- `lyrics_toggle`, `lyrics_fetch`: dispatch per service; Yandex `Api::lyrics(&t)`, SC/VK `crate::anticensor::public_lyrics(&t)` or `public_lyrics_any` (check function signatures), YT `crate::yt::caption_lyrics(&raw_id)`; if `synced` non-empty use sync lines and compute current each tick in `sync_player` (`set_int(lyrics_current)`), else `text` plain lines; cache in `st.lyrics` by track id.
- `more-toggle`, `track-artist-clicked`.
- `check_updates_now`, `install_update`, updater integration (see §5).
- Slint wheel drag: `wheel-changed(idx)` sets `st.wheel_center = idx`, `ui.set_wheel_center(idx)`.
- Search: `search_submitted(q)` → debounce in Rust? Slint can debounce with a `Timer` (350ms after `edited`) then call `search-submitted(text)`; Rust sets `search_query`, bumps `search_gen`, spawns search for current `service` + `search_tab`.
- Keep `refresh_visible` pattern but adapt to new pages: pick models by current visible page.

## 4. Backend helpers lane (`src/vk.rs`, `src/sc.rs`, `src/yt.rs`, `src/api.rs`)

Add minimal helpers (with `#[cfg(test)]` unit tests where logic is pure):

- `vk::artist(query_or_id: &str) -> Res<(String, Option<String>, Vec<Track>)>`: VK API: search artists via `audio.get`? VK audio API has no artist endpoint; strategy: use `catalog`? Keep simple & robust:
  - `vk::artist_tracks(name: &str, performer_id: Option<&str>) -> Res<Vec<Track>>`: `audio.search` by artist name (q=name, performer_only=1) if available in vk.rs current API layer (inspect `vk::search` / `vk::my_music` implementations for the call pattern, e.g. `POST audio.get`/`execute`), else filter by `t.artists` from `audio.get`/my_music? If VK API `audio.search` isn't available, fallback: `vk::search(name)` filtered by `artists` contains name.
  - `vk::artist_photo(id_or_name: &str) -> Option<String>`: `users.get`/`groups.getById` photo_200/photo_400.
- `vk.rs` covers: `vk::cover_from` already reads album thumb; improve `VkTrack` cover: if album thumb missing, use `performer photo` via cached map (`users.get`/`groups.getById` batch by owner_id/performer id if available in audio item `performer_id`/`main_artists[].id`), else empty. Cache in memory `OnceLock<Mutex<HashMap<String,String>>>`; if VK response has `album.thumb` – keep. Verify JSON fields on real responses not possible offline — code defensively.
- `sc.rs`: nothing new required if `user/user_tracks/user_playlists/related/search_users/search_playlists/wave_tracks` exist (they do); maybe add `sc::track_cover` not needed.
- `yt.rs`: add `yt::search_playlists(query) -> Res<Vec<YtCard>>` using the innertube `music/search` filter for playlists if simple (inspect existing `yt::search`); if the request shape is unclear, skip and return own library playlists filtered by query.
- `api.rs`: nothing needed for Yandex (artist_full, search, lyrics, album, artist_tracks exist). If `Api::search` kind mapping needs a helper doc, add comment only.

## 5. Update system contract

### `src/update.rs` (android-updater lane; desktop lane only reads it)

```rust
pub struct Release {
    pub version: String,
    pub page: String,
    pub exe: Option<(String, u64, String)>,   // windows desktop
    pub apk: Option<(String, u64, String)>,   // android asset (url, size, sha256 hex)
    pub notes: String,                        // release body (trim to 4000 chars)
}
pub fn check() -> Result<Option<Release>, String>;   // unchanged semantics; picks asset by platform
pub fn download_apk(r: &Release, dest: &std::path::Path) -> Result<std::path::PathBuf, String>;
```

- Asset name on Android: `music-rust-android-arm64-v8a.apk` (aarch64) / `music-rust-android-x86_64.apk` (x86_64), using `std::env::consts::ARCH`.
- `notes`: `v.get("body").and_then(|b| b.as_str()).unwrap_or("")`, truncated 4000 chars.
- Tests: `asset_name()` mapping test.

### Android native (android-updater lane)

- New `android/java/ru/zxcpap14/musicrust/ApkProvider.java` (ContentProvider serving files from `context.getCacheDir()/updates/`, authority `ru.zxcpap14.musicrust.apk`, exported=false, grantUriPermissions=true; implements openFile, query (MatrixCursor with `_display_name`, `_size`), getType → `application/vnd.android.package-archive`).
- New `android/java/ru/zxcpap14/musicrust/Updater.java`:
  ```java
  public static boolean installApk(Context ctx, String path) // builds content://ru.zxcpap14.musicrust.apk/<file name>, ACTION_VIEW + FLAG_GRANT_READ_URI_PERMISSION | FLAG_ACTIVITY_NEW_TASK, setDataAndType, startActivity in try/catch
  ```
- `android/AndroidManifest.xml`: add `<uses-permission android:name="android.permission.REQUEST_INSTALL_PACKAGES" />`, register `<provider android:name="ru.zxcpap14.musicrust.ApkProvider" android:authorities="ru.zxcpap14.musicrust.apk" android:exported="false" android:grantUriPermissions="true" />`.
- `src/sys/android.rs`: `pub(crate) fn install_apk(path: &str) -> bool` (JNI: call static `Updater.installApk` with activity context via `with_env`). Note `with_env` passes activity as `&JObject`; the Java method takes Context.
- Note: Java compile is vanilla javac (no androidx) — only `android.*` classes.

### Desktop (desktop-updates lane): `ui/state.slint`, `ui/account.slint`, `ui/app.slint`, `src/gui.rs`

- `ui/state.slint` add:
  ```
  in property <bool> update-checking;
  in property <string> update-status;
  callback update-check();
  ```
- `ui/account.slint` (settings list): keep existing «Проверять обновления» toggle; add a row right after it:
  `SettingItem { title: T.t("Проверить обновления"); desc: App.update-checking ? T.t("Проверяем…") : App.update-status != "" ? App.update-status : T.t("Спросить GitHub о новой версии"); clicked => { App.update-check(); } }`
  plus when `App.update-version != ""` the desc shows «Доступна версия X»; if available, clicking row triggers `App.update-install()` instead of check? Simpler: separate row «Проверить обновления» runs check; existing toast handles install. Also update existing «GitHub» row desc when available.
- `src/gui.rs`: add a handler for `update-check`: spawn thread (guard with static `UPDATE_CHECKING: AtomicBool`), call `crate::update::check()`, store result in static, set `app.set_update_checking(false)`, `app.set_update_status(...)`, if `Some(r)` → set `update-version = r.version` (triggers existing toast with «Обновить»). Statuses: Ok(None) → «Установлена последняя версия (v1.3.8-sc)»; Ok(Some(r)) → «Доступна версия {r.version}»; Err(e) → «Не удалось проверить: {e}». Set `update-checking = true` immediately on click.
- The startup auto-check stays; `check_updates` toggle keeps gating periodic/auto check only.
- Mobile will use the same `Release`/`check`/`download_apk` API.

## 6. File ownership (no two lanes edit the same file)

| Lane            | Files                                                                                                                                                   |
| --------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| android-updater | `src/update.rs`, `src/sys/android.rs`, `android/java/ru/zxcpap14/musicrust/ApkProvider.java` (new), `Updater.java` (new), `android/AndroidManifest.xml` |
| desktop-updates | `ui/state.slint`, `ui/account.slint`, `ui/app.slint`, `src/gui.rs`                                                                                      |
| backend         | `src/vk.rs`, `src/sc.rs`, `src/yt.rs`                                                                                                                   |
| mobile-ui       | `ui/mobile/app.slint`, `ui/mobile/theme.slint`                                                                                                          |
| mobile-rust     | `src/gui_mobile.rs` (+ `src/config.rs` only if `check_updates` field missing)                                                                           |

`sender` wiring in mobile-rust expects from android-updater exactly: `crate::update::{check, download_apk, Release}` and `crate::sys::android::install_apk(&str) -> bool` (re-exported as `crate::sys::install_apk` if sys module exposes it — check `src/sys/mod.rs`; if needed add re-export in `src/sys/android.rs` only under android cfg: desktop-updater must not rely on it).
From backend lane mobile-rust expects: `vk::artist_tracks`, `vk::artist_photo`. SC/YT use existing functions.

## 7. Verification checklist (orchestrator, emulator)

1. All 4 services × all 4 tabs: no overlapping pages; service sheet switches service+accent; header chip shows current service.
2. Yandex wheel drags by finger, snaps, plate updates; mode pill + X resets; header doesn't overlap title.
3. Track artist tap → Artist page (Yandex; SC/VK/YT when data allows); artist play/wave/rows/cards.
4. Player: swipe down closes; swipe left/right on cover next/prev; «…» menu; «Текст» lyrics for Yandex track and plain text for SC/VK; sync highlight.
5. Search tab: tabs/chips, tracks/artists/albums/playlists; no stale results after switching service.
6. Collection: likes card, artists row, playlists grid; sub page; playlists don't lag on scroll.
7. VK covers not black: album thumb or artist photo or initials placeholder.
8. Mini player above all pages, under player.
9. Updates: settings block shows version; «Проверить обновления» result; toggle persists; desktop build compiles with new settings row.
10. Memory/logcheck: no ANR, PSS sane, log.txt no panics.
