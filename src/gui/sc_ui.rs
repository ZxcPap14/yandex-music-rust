//! Режим SoundCloud: переключение сервиса, поиск, страницы, лайки и история.

use super::*;

impl Ctx {
    pub(super) fn yt_refresh_account(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let auth = crate::sc::yt_auth();
        app.set_yt_logged_in(auth.is_some());
        app.set_yt_user_name(auth.as_ref().map(|a| a.name.clone()).unwrap_or_default().into());
        let browsers: Vec<SharedString> = crate::yt::browsers().into_iter().map(SharedString::from).collect();
        app.set_yt_browsers(ModelRc::from(Rc::new(VecModel::from(browsers))));
        // Сессия YouTube могла истечь: если YouTube явно ответил «не вошёл» — сбрасываем
        // вход, чтобы лайки не падали с HTTP 400, а приложение просило войти заново.
        if let Some(a) = auth {
            crate::net::background(move || {
                if crate::yt::auth_alive(&a) != Some(false) {
                    return;
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if crate::sc::yt_auth().is_some_and(|cur| cur.sapisid == a.sapisid) {
                        crate::sc::set_yt_auth(None);
                        let _ = crate::config::log("YouTube Music: сессия истекла — нужен повторный вход".to_string());
                        with_ctx(|c| c.yt_refresh_account());
                    }
                });
            });
        }
    }

    pub(super) fn sc_refresh_account(self: &Rc<Self>) {
        self.yt_refresh_account();
        let ui = self.ui();
        let app = ui.global::<App>();
        let logged = if app.get_service() == 3 { crate::vk::is_logged_in() } else { crate::sc::is_logged_in() };
        app.set_sc_logged_in(logged);
        let likes_all = crate::sc::local_likes();
        let likes_n = match app.get_service() {
            2 => likes_all.iter().filter(|t| t.id.starts_with("yt:")).count(),
            3 => likes_all.iter().filter(|t| t.id.starts_with("vk:")).count(),
            _ => likes_all.iter().filter(|t| !t.id.starts_with("yt:") && !t.id.starts_with("sc:yt:") && !t.id.starts_with("vk:")).count(),
        };
        app.set_sc_likes_count(likes_n as i32);
        if !logged {
            app.set_sc_user_name(SharedString::new());
            app.set_sc_user_avatar(Image::default());
            return;
        }
        if !app.get_sc_user_name().is_empty() {
            return;
        }
        if app.get_service() == 3 {
            let u = crate::vk::user();
            app.set_sc_user_name(u.name.clone().into());
            if !u.avatar.is_empty() {
                let weak = self.ui.clone();
                let size = self.size_for(40.0);
                self.images.get(&crate::api::pic(&u.avatar, size), size, move |img| {
                    if let Some(ui) = weak.upgrade() {
                        ui.global::<App>().set_sc_user_avatar(img.clone());
                    }
                });
            }
            return;
        }
        let weak = self.ui.clone();
        crate::net::background(move || {
            let me = crate::sc::me();
            let liked = crate::sc::liked_tracks().map(|t| t.len() as i32).ok();
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                if let Some(n) = liked {
                    let ui = c.ui();
                    if ui.global::<App>().get_service() != 2 {
                        ui.global::<App>().set_sc_likes_count(n);
                    }
                }
                let Ok(u) = me else { return };
                if let Some(ui) = weak.upgrade() {
                    let app = ui.global::<App>();
                    app.set_sc_user_name(u.username.clone().into());
                    if !u.avatar.is_empty() {
                        let size = c.size_for(40.0);
                        let w2 = weak.clone();
                        c.images.get(&crate::api::pic(&u.avatar, size), size, move |img| {
                            if let Some(ui) = w2.upgrade() {
                                ui.global::<App>().set_sc_user_avatar(img.clone());
                            }
                        });
                    }
                }
            }));
        });
    }

    pub(super) fn service(self: &Rc<Self>, svc: i32) {
        let svc = svc.clamp(0, 3);
        if !self.st.borrow().cfg.service_enabled(svc) {
            return;
        }
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_service() == svc {
            return;
        }
        // В Яндекс нельзя войти без авторизации: если она пропущена, снова показываем выбор сервиса.
        if svc == 0 && self.st.borrow().uid.is_empty() {
            self.show_login_chooser();
            return;
        }
        app.set_service(svc);
        crate::sc::set_last_service(svc);
        app.set_sc_account_open(false);
        app.set_sc_user_name(SharedString::new());
        app.set_sc_user_avatar(Image::default());
        self.sc_refresh_account();
        // Сбрасываем состояние поиска/списков при любом переключении сервиса, чтобы
        // отставший ответ прошлого сервиса не попал в новый.
        app.set_sc_query(SharedString::new());
        app.set_sc_loading(false);
        app.set_sc_error(SharedString::new());
        app.set_sc_empty(SharedString::new());
        app.set_sc_tracks(ModelRc::default());
        app.set_sc_playlists(ModelRc::default());
        app.set_sc_artists(ModelRc::default());
        app.set_sc_list_tracks(ModelRc::default());
        {
            let mut st = self.st.borrow_mut();
            st.sc_gen += 1;
            st.sc_tracks.clear();
            st.sc_playlists.clear();
            st.sc_artists.clear();
            st.sc_list_tracks.clear();
            st.sc_list_all.clear();
            st.sc_query.clear();
        }
        // Возврат на последнюю страницу этого сервиса из прошлой сессии.
        let saved = self.st.borrow().cfg.last_routes.get(svc as usize).cloned().unwrap_or_default();
        let restored = Self::parse_route(&saved).filter(|(p, k)| Self::route_belongs(svc, *p, k.as_deref()));
        if let Some((page, key)) = restored {
            self.navigate(page, key, true);
        } else if svc == 2 || svc == 3 {
            // YouTube Music / ВКонтакте: главная — плейлисты и «Моя музыка».
            self.navigate(Page::ScPlaylists, None, true);
        } else if svc == 1 {
            self.navigate(Page::ScHome, None, true);
        } else {
            self.navigate(Page::Wave, None, true);
        }
    }

    fn sc_set_cover(self: &Rc<Self>, uri: &str, css: f32) {
        if uri.is_empty() {
            return;
        }
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_sc_cover(Image::default());
        let size = self.size_for(css);
        let weak = self.ui.clone();
        self.images.get(&crate::api::pic(uri, size), size, move |img| {
            if let Some(ui) = weak.upgrade() {
                ui.global::<App>().set_sc_cover(img.clone());
            }
        });
    }

    fn sc_playlist_model(&self, pls: &[crate::sc::ScPlaylist]) -> ModelRc<ScCard> {
        let items: Vec<ScCard> = pls
            .iter()
            .map(|p| ScCard {
                id: p.id.clone().into(),
                title: p.title.clone().into(),
                subtitle: format!("{} · {} треков", p.author, p.track_count).into(),
                cover: Image::default(),
                round: false,
            })
            .collect();
        let model = Rc::new(VecModel::from(items));
        for (i, p) in pls.iter().enumerate() {
            self.load_cover(&model, i, Some(p.cover.as_str()), 160.0, |r, img| r.cover = img);
        }
        ModelRc::from(model)
    }

    /// Модель карточек для подборок YouTube Music (`author` уже содержит готовую подпись).
    /// Модель секций подборок YouTube Music (заголовок + сетка карточек).
    fn yt_sections_model(&self, secs: &[crate::yt::YtSection]) -> ModelRc<ScCardSection> {
        let mut rows: Vec<ScCardSection> = Vec::new();
        for s in secs {
            let items: Vec<ScCard> = s
                .cards
                .iter()
                .map(|p| ScCard {
                    id: format!("ytbrowse:{}", p.id).into(),
                    title: p.title.clone().into(),
                    subtitle: p.subtitle.clone().into(),
                    cover: Image::default(),
                    round: false,
                })
                .collect();
            let model = Rc::new(VecModel::from(items));
            for (i, p) in s.cards.iter().enumerate() {
                self.load_cover(&model, i, Some(p.cover.as_str()), 160.0, |r, img| r.cover = img);
            }
            rows.push(ScCardSection { title: s.title.clone().into(), items: ModelRc::from(model) });
        }
        ModelRc::from(Rc::new(VecModel::from(rows)))
    }

    fn yt_playlist_model(&self, pls: &[crate::sc::ScPlaylist]) -> ModelRc<ScCard> {
        let items: Vec<ScCard> = pls
            .iter()
            .map(|p| ScCard {
                id: p.id.clone().into(),
                title: p.title.clone().into(),
                subtitle: p.author.clone().into(),
                cover: Image::default(),
                round: false,
            })
            .collect();
        let model = Rc::new(VecModel::from(items));
        for (i, p) in pls.iter().enumerate() {
            self.load_cover(&model, i, Some(p.cover.as_str()), 160.0, |r, img| r.cover = img);
        }
        ModelRc::from(model)
    }

    fn sc_artist_model(&self, us: &[crate::sc::ScUser]) -> ModelRc<ScCard> {
        let items: Vec<ScCard> = us
            .iter()
            .map(|u| ScCard {
                id: u.id.clone().into(),
                title: u.username.clone().into(),
                subtitle: format!("{} подписчиков", u.followers).into(),
                cover: Image::default(),
                round: true,
            })
            .collect();
        let model = Rc::new(VecModel::from(items));
        for (i, u) in us.iter().enumerate() {
            self.load_cover(&model, i, Some(u.avatar.as_str()), 96.0, |r, img| r.cover = img);
        }
        ModelRc::from(model)
    }

    pub(super) fn sc_run_search(self: &Rc<Self>, text: String) {
        let ui = self.ui();
        let app = ui.global::<App>();
        self.st.borrow_mut().sc_timer = None;
        let text = text.trim().to_string();
        let gen = {
            let mut st = self.st.borrow_mut();
            st.sc_gen += 1;
            if text.is_empty() {
                st.sc_tracks.clear();
                st.sc_playlists.clear();
                st.sc_artists.clear();
            } else {
                st.sc_retry = Some((0, text.clone()));
            }
            st.sc_gen
        };
        app.set_sc_loading(false);
        app.set_sc_error(SharedString::new());
        app.set_sc_empty(SharedString::new());
        if text.is_empty() {
            app.set_sc_tracks(ModelRc::default());
            app.set_sc_playlists(ModelRc::default());
            app.set_sc_artists(ModelRc::default());
            return;
        }
        app.set_sc_loading(true);
        self.st.borrow_mut().sc_tracks.clear();
        if app.get_service() == 2 {
            app.set_sc_playlists(ModelRc::default());
            app.set_sc_artists(ModelRc::default());
            self.st.borrow_mut().sc_playlists.clear();
            self.st.borrow_mut().sc_artists.clear();
            crate::net::background(move || {
                let tracks = crate::yt::search(&text, 20);
                let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                    if c.st.borrow().sc_gen != gen {
                        return;
                    }
                    let ui = c.ui();
                    let app = ui.global::<App>();
                    app.set_sc_loading(false);
                    match tracks {
                        Ok(list) => {
                            c.st.borrow_mut().sc_tracks = list.clone();
                            app.set_sc_tracks(c.track_model(&list));
                            if list.is_empty() {
                                app.set_sc_empty("Ничего не нашлось — попробуйте другой запрос".into());
                            }
                        }
                        Err(e) => app.set_sc_error(e.into()),
                    }
                }));
            });
            return;
        }
        if app.get_service() == 3 {
            app.set_sc_playlists(ModelRc::default());
            app.set_sc_artists(ModelRc::default());
            self.st.borrow_mut().sc_playlists.clear();
            self.st.borrow_mut().sc_artists.clear();
            crate::net::background(move || {
                let tracks = crate::vk::search(&text);
                let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                    if c.st.borrow().sc_gen != gen {
                        return;
                    }
                    let ui = c.ui();
                    let app = ui.global::<App>();
                    app.set_sc_loading(false);
                    match tracks {
                        Ok(list) => {
                            c.st.borrow_mut().sc_tracks = list.clone();
                            app.set_sc_tracks(c.track_model(&list));
                            if list.is_empty() {
                                app.set_sc_empty("Ничего не нашлось — попробуйте другой запрос".into());
                            }
                        }
                        Err(e) => app.set_sc_error(e.into()),
                    }
                }));
            });
            return;
        }
        crate::net::background(move || {
            let tracks = crate::sc::search(&text);
            let playlists = crate::sc::search_playlists(&text).unwrap_or_default();
            let users = crate::sc::search_users(&text).unwrap_or_default();
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                if c.st.borrow().sc_gen != gen {
                    return;
                }
                let ui = c.ui();
                let app = ui.global::<App>();
                app.set_sc_loading(false);
                match tracks {
                    Ok(s) => {
                        c.st.borrow_mut().sc_tracks = s.tracks.clone();
                        c.st.borrow_mut().sc_playlists = playlists.clone();
                        c.st.borrow_mut().sc_artists = users.clone();
                        app.set_sc_tracks(c.track_model(&s.tracks));
                        app.set_sc_playlists(c.sc_playlist_model(&playlists));
                        app.set_sc_artists(c.sc_artist_model(&users));
                        if s.tracks.is_empty() && playlists.is_empty() && users.is_empty() {
                            app.set_sc_empty("Ничего не нашлось — попробуйте другой запрос".into());
                        }
                    }
                    Err(e) => app.set_sc_error(e.into()),
                }
            }));
        });
    }

    pub(super) fn sc_search_edited(self: &Rc<Self>, text: String) {
        let ui = self.ui();
        let app = ui.global::<App>();
        self.st.borrow_mut().sc_query = text.clone();
        let t = Timer::default();
        t.start(TimerMode::SingleShot, Duration::from_millis(450), move || with_ctx(|c| {
            if c.st.borrow().sc_query == text {
                c.sc_run_search(text.clone());
            }
        }));
        self.st.borrow_mut().sc_timer = Some(t);
        let _ = app;
    }

    pub(super) fn sc_submit(self: &Rc<Self>, text: String) {
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_sc_query(text.clone().into());
        self.st.borrow_mut().sc_query = text.clone();
        if app.get_page() != Page::ScSearch {
            self.navigate(Page::ScSearch, None, true);
        }
        self.sc_run_search(text);
    }

    /// Кладёт полный список `all` и показывает отфильтрованную по `sc-list-query` часть.
    fn sc_show_list(self: &Rc<Self>, all: Vec<Track>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let q = app.get_sc_list_query().trim().to_lowercase();
        let shown: Vec<Track> = if q.is_empty() {
            all.clone()
        } else {
            all.iter()
                .filter(|t| t.title.to_lowercase().contains(&q) || t.artists.to_lowercase().contains(&q))
                .cloned()
                .collect()
        };
        {
            let mut st = self.st.borrow_mut();
            st.sc_list_tracks = shown.clone();
            st.sc_list_all = all;
        }
        app.set_sc_list_tracks(self.track_model(&shown));
    }

    pub(super) fn sc_list_search(self: &Rc<Self>, _text: &str) {
        let all = self.st.borrow().sc_list_all.clone();
        self.sc_show_list(all);
    }

    pub(super) fn sc_load_playlist(self: &Rc<Self>, id: String) {
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_sc_list_query(SharedString::new());
        let gen = {
            let mut st = self.st.borrow_mut();
            st.sc_gen += 1;
            st.sc_playlist_id = Some(id.clone());
            st.sc_retry = Some((2, id.clone()));
            st.sc_list_tracks.clear();
            st.sc_list_all.clear();
            st.sc_gen
        };
        app.set_sc_loading(true);
        app.set_sc_error(SharedString::new());
        app.set_sc_title(SharedString::new());
        app.set_sc_meta(SharedString::new());
        app.set_sc_kind_label("Плейлист".into());
        app.set_sc_cover(Image::default());
        app.set_sc_list_tracks(ModelRc::default());
        // ВКонтакте: «Моя музыка» (`vk:my`) и плейлисты (`vkpl:…`).
        if id == "vk:my" || id.starts_with("vkpl:") {
            let mine = id == "vk:my";
            crate::net::background(move || {
                let res = if mine {
                    crate::vk::my_music().map(|tracks| {
                        let n = tracks.len() as u64;
                        let u = crate::vk::user();
                        crate::sc::ScPlaylist {
                            id: "vk:my".into(),
                            title: "Моя музыка".into(),
                            author: u.name,
                            author_id: u.id,
                            track_count: n,
                            duration_ms: 0,
                            cover: String::new(),
                            tracks,
                        }
                    })
                } else {
                    crate::vk::playlist(&id)
                };
                let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                    if c.st.borrow().sc_gen != gen {
                        return;
                    }
                    let ui = c.ui();
                    let app = ui.global::<App>();
                    app.set_sc_loading(false);
                    match res {
                        Ok(p) => {
                            app.set_sc_title(p.title.clone().into());
                            app.set_sc_kind_label(if mine { "ВКонтакте" } else { "Плейлист" }.into());
                            let meta = if mine {
                                format!("{} · {}", p.author, plural(p.track_count, "трек", "трека", "треков"))
                            } else {
                                plural(p.track_count.max(p.tracks.len() as u64), "трек", "трека", "треков")
                            };
                            app.set_sc_meta(meta.into());
                            let cover = if p.cover.is_empty() {
                                p.tracks.first().and_then(|t| t.cover.clone()).unwrap_or_default()
                            } else {
                                p.cover.clone()
                            };
                            c.sc_show_list(p.tracks.clone());
                            c.sc_set_cover(&cover, 164.0);
                        }
                        Err(e) => app.set_sc_error(e.into()),
                    }
                }));
            });
            return;
        }
        // YouTube Music: подборка/микс (`ytbrowse:VL…`) или канал исполнителя (`ytartist:UC…`).
        let yt = id.strip_prefix("ytbrowse:").map(|b| (b.to_string(), "YouTube Music"))
            .or_else(|| id.strip_prefix("ytartist:").map(|b| (b.to_string(), "Исполнитель")));
        if let Some((browse, kind)) = yt {
            let artist = kind == "Исполнитель";
            crate::net::background(move || {
                let res = if artist { crate::yt::artist(&browse) } else { crate::yt::browse_playlist(&browse) };
                let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                    if c.st.borrow().sc_gen != gen {
                        return;
                    }
                    let ui = c.ui();
                    let app = ui.global::<App>();
                    app.set_sc_loading(false);
                    match res {
                        Ok(list) => {
                            app.set_sc_kind_label(kind.into());
                            app.set_sc_title(list.title.clone().into());
                            let meta = if list.subtitle.is_empty() {
                                format!("{} треков", list.tracks.len())
                            } else {
                                format!("{} · {} треков", list.subtitle, list.tracks.len())
                            };
                            app.set_sc_meta(meta.into());
                            c.sc_show_list(list.tracks.clone());
                            c.sc_set_cover(&list.cover, 164.0);
                        }
                        Err(e) => app.set_sc_error(e.into()),
                    }
                }));
            });
            return;
        }
        crate::net::background(move || {
            let res = crate::sc::playlist(&id);
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                if c.st.borrow().sc_gen != gen {
                    return;
                }
                let ui = c.ui();
                let app = ui.global::<App>();
                app.set_sc_loading(false);
                match res {
                    Ok(p) => {
                        app.set_sc_title(p.title.clone().into());
                        let dur = p.duration_ms / 60_000;
                        app.set_sc_meta(format!("{} · {} треков · {} мин", p.author, p.track_count, dur.max(1)).into());
                        c.sc_show_list(p.tracks.clone());
                        c.sc_set_cover(&p.cover, 164.0);
                    }
                    Err(e) => app.set_sc_error(e.into()),
                }
            }));
        });
    }

    pub(super) fn sc_load_artist(self: &Rc<Self>, id: String) {
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_sc_list_query(SharedString::new());
        let gen = {
            let mut st = self.st.borrow_mut();
            st.sc_gen += 1;
            st.sc_artist_id = Some(id.clone());
            st.sc_retry = Some((1, id.clone()));
            st.sc_list_tracks.clear();
            st.sc_list_all.clear();
            st.sc_gen
        };
        app.set_sc_loading(true);
        app.set_sc_error(SharedString::new());
        app.set_sc_title(SharedString::new());
        app.set_sc_meta(SharedString::new());
        app.set_sc_cover(Image::default());
        app.set_sc_list_tracks(ModelRc::default());
        crate::net::background(move || {
            if let Some(vk_id) = id.strip_prefix("vk:") {
                // Карточка исполнителя ВКонтакте: треки по id/имени, фото из кэша.
                let res = crate::vk::artist(vk_id);
                let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                    if c.st.borrow().sc_gen != gen {
                        return;
                    }
                    let ui = c.ui();
                    let app = ui.global::<App>();
                    app.set_sc_loading(false);
                    match res {
                        Ok((name, photo, ts)) => {
                            app.set_sc_title(if name.is_empty() { "Исполнитель".into() } else { name.into() });
                            app.set_sc_meta(format!("{} · ВКонтакте", plural(ts.len() as u64, "трек", "трека", "треков")).into());
                            let cover = photo.filter(|p| !p.is_empty()).or_else(|| ts.first().and_then(|t| t.cover.clone())).unwrap_or_default();
                            c.sc_set_cover(&cover, 100.0);
                            c.sc_show_list(ts);
                        }
                        Err(e) => app.set_sc_error(e.into()),
                    }
                }));
                return;
            }
            let user = crate::sc::user(&id);
            let tracks = crate::sc::user_tracks(&id);
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                if c.st.borrow().sc_gen != gen {
                    return;
                }
                let ui = c.ui();
                let app = ui.global::<App>();
                app.set_sc_loading(false);
                match tracks {
                    Ok(ts) => {
                        // Анонимный /users/{id} может ответить 401: имя и аватар берём из трека.
                        let u = user.unwrap_or_else(|_| crate::sc::ScUser {
                            username: ts.first().map(|t| t.artists.clone()).unwrap_or_default(),
                            ..Default::default()
                        });
                        let cover = if u.avatar.is_empty() {
                            ts.first().and_then(|t| t.cover.clone()).unwrap_or_default()
                        } else {
                            u.avatar.clone()
                        };
                        app.set_sc_title(if u.username.is_empty() { "Исполнитель".into() } else { u.username.clone().into() });
                        let mut meta = Vec::new();
                        if u.followers > 0 {
                            meta.push(format!("{} подписчиков", u.followers));
                        }
                        meta.push(format!("{} треков", u.track_count.max(ts.len() as u64)));
                        app.set_sc_meta(meta.join(" · ").into());
                        c.sc_set_cover(&cover, 100.0);
                        c.sc_show_list(ts);
                    }
                    Err(e) => app.set_sc_error(e.into()),
                }
            }));
        });
    }

    pub(super) fn sc_load_favorites(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_service() == 3 {
            let gen = {
                let mut st = self.st.borrow_mut();
                st.sc_gen += 1;
                st.sc_list_tracks.clear();
                st.sc_list_all.clear();
                st.sc_retry = Some((3, String::new()));
                st.sc_gen
            };
            if !crate::vk::is_logged_in() {
                let tracks: Vec<Track> = crate::sc::local_likes().into_iter().filter(|t| t.id.starts_with("vk:")).collect();
                app.set_sc_loading(false);
                app.set_sc_error(SharedString::new());
                app.set_sc_empty(SharedString::new());
                app.set_sc_meta(format!("{} треков", tracks.len()).into());
                app.set_sc_likes_count(tracks.len() as i32);
                self.sc_show_list(tracks);
                return;
            }
            app.set_sc_loading(true);
            app.set_sc_error(SharedString::new());
            app.set_sc_empty(SharedString::new());
            app.set_sc_list_tracks(ModelRc::default());
            crate::net::background(move || {
                let res = crate::vk::liked_tracks();
                let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                    if c.st.borrow().sc_gen != gen {
                        return;
                    }
                    let ui = c.ui();
                    let app = ui.global::<App>();
                    app.set_sc_loading(false);
                    match res {
                        Ok(tracks) => {
                            crate::sc::sync_vk_likes(&tracks);
                            app.set_sc_meta(format!("{} треков", tracks.len()).into());
                            app.set_sc_likes_count(tracks.len() as i32);
                            c.sc_show_list(tracks);
                        }
                        Err(e) => {
                            let _ = crate::config::log(format!("ВКонтакте: «Моя музыка» не загрузилась: {e}"));
                            app.set_sc_error(e.into());
                        }
                    }
                }));
            });
            return;
        }
        if app.get_service() == 2 {
            if crate::yt::logged_in() {
                let gen = {
                    let mut st = self.st.borrow_mut();
                    st.sc_gen += 1;
                    st.sc_list_tracks.clear();
                    st.sc_list_all.clear();
                    st.sc_retry = Some((3, String::new()));
                    st.sc_gen
                };
                app.set_sc_loading(true);
                app.set_sc_error(SharedString::new());
                app.set_sc_empty(SharedString::new());
                app.set_sc_list_tracks(ModelRc::default());
                crate::net::background(move || {
                    let res = crate::yt::liked_tracks();
                    let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                        if c.st.borrow().sc_gen != gen {
                            return;
                        }
                        let ui = c.ui();
                        let app = ui.global::<App>();
                        app.set_sc_loading(false);
                        match res {
                            Ok(tracks) if !tracks.is_empty() => {
                                crate::sc::sync_yt_likes(&tracks);
                                app.set_sc_meta(format!("{} треков", tracks.len()).into());
                                app.set_sc_likes_count(tracks.len() as i32);
                                c.sc_show_list(tracks);
                            }
                            Ok(_) => {
                                // Пусто в аккаунте — показываем локальные лайки.
                                let tracks: Vec<Track> = crate::sc::local_likes().into_iter().filter(|t| t.id.starts_with("yt:")).collect();
                                app.set_sc_meta(format!("{} треков", tracks.len()).into());
                                app.set_sc_likes_count(tracks.len() as i32);
                                c.sc_show_list(tracks);
                            }
                            Err(e) => {
                                let _ = crate::config::log(format!("YouTube Music: лайки из аккаунта не загрузились: {e}"));
                                c.toast(format!("Мне нравится: {e}"));
                                let tracks: Vec<Track> = crate::sc::local_likes().into_iter().filter(|t| t.id.starts_with("yt:")).collect();
                                app.set_sc_meta(format!("{} треков", tracks.len()).into());
                                app.set_sc_likes_count(tracks.len() as i32);
                                c.sc_show_list(tracks);
                            }
                        }
                    }));
                });
                return;
            }
            // YouTube Music без входа: лайки только локальные (sc.json, ключи sc:yt:…).
            self.st.borrow_mut().sc_gen += 1;
            let tracks: Vec<Track> = crate::sc::local_likes().into_iter().filter(|t| t.id.starts_with("yt:")).collect();
            app.set_sc_loading(false);
            app.set_sc_error(SharedString::new());
            app.set_sc_empty(SharedString::new());
            app.set_sc_meta(format!("{} треков", tracks.len()).into());
            app.set_sc_likes_count(tracks.len() as i32);
            self.sc_show_list(tracks);
            return;
        }
        let gen = {
            let mut st = self.st.borrow_mut();
            st.sc_gen += 1;
            st.sc_list_tracks.clear();
            st.sc_list_all.clear();
            st.sc_retry = Some((3, String::new()));
            st.sc_gen
        };
        app.set_sc_loading(true);
        app.set_sc_error(SharedString::new());
        app.set_sc_list_tracks(ModelRc::default());
        crate::net::background(move || {
            let res = crate::sc::liked_tracks();
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                if c.st.borrow().sc_gen != gen {
                    return;
                }
                let ui = c.ui();
                let app = ui.global::<App>();
                app.set_sc_loading(false);
                match res {
                    Ok(tracks) => {
                        app.set_sc_meta(format!("{} треков", tracks.len()).into());
                        app.set_sc_likes_count(tracks.len() as i32);
                        c.sc_show_list(tracks);
                    }
                    Err(e) => app.set_sc_error(e.into()),
                }
            }));
        });
    }

    pub(super) fn sc_load_history(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_sc_list_query(SharedString::new());
        {
            let mut list = crate::sc::history_list();
            match app.get_service() {
                2 => list.retain(|t| t.id.starts_with("yt:")),
                3 => list.retain(|t| t.id.starts_with("vk:")),
                _ => list.retain(|t| !t.id.starts_with("yt:") && !t.id.starts_with("vk:")),
            }
            let mut st = self.st.borrow_mut();
            st.sc_gen += 1;
            st.sc_list_tracks = list;
        }
        let tracks = self.st.borrow().sc_list_tracks.clone();
        app.set_sc_loading(false);
        app.set_sc_error(SharedString::new());
        self.sc_show_list(tracks);
    }

    pub(super) fn sc_load_playlists(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let gen = {
            let mut st = self.st.borrow_mut();
            st.sc_gen += 1;
            st.sc_retry = Some((4, String::new()));
            st.sc_playlists.clear();
            st.sc_gen
        };
        app.set_sc_loading(true);
        app.set_sc_error(SharedString::new());
        app.set_sc_empty(SharedString::new());
        app.set_sc_playlists(ModelRc::default());
        app.set_sc_sections(ModelRc::default());
        if app.get_service() == 2 {
            crate::net::background(move || {
                let res = crate::yt::collections();
                let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                    if c.st.borrow().sc_gen != gen {
                        return;
                    }
                    let ui = c.ui();
                    let app = ui.global::<App>();
                    app.set_sc_loading(false);
                    match res {
                        Ok(secs) => {
                            let _ = crate::config::log(format!(
                                "YouTube Music: подборки — секций {}: {}",
                                secs.len(),
                                secs.iter().map(|s| format!("{} ({})", s.title, s.cards.len())).collect::<Vec<_>>().join(", ")
                            ));
                            app.set_sc_sections(c.yt_sections_model(&secs));
                        }
                        Err(e) => app.set_sc_error(e.into()),
                    }
                }));
            });
            return;
        }
        if app.get_service() == 3 {
            if !crate::vk::is_logged_in() {
                app.set_sc_loading(false);
                app.set_sc_empty("Войдите во ВКонтакте, чтобы увидеть свою музыку".into());
                return;
            }
            crate::net::background(move || {
                let res = crate::vk::playlists();
                let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                    if c.st.borrow().sc_gen != gen {
                        return;
                    }
                    let ui = c.ui();
                    let app = ui.global::<App>();
                    app.set_sc_loading(false);
                    match res {
                        Ok(pls) => {
                            c.st.borrow_mut().sc_playlists = pls.clone();
                            app.set_sc_playlists(c.sc_playlist_model(&pls));
                        }
                        Err(e) => app.set_sc_error(e.into()),
                    }
                }));
            });
            return;
        }
        let uid = crate::sc::session().map(|s| s.user_id).unwrap_or_default();
        if uid.is_empty() {
            app.set_sc_loading(false);
            app.set_sc_empty("Войдите в SoundCloud, чтобы увидеть свои плейлисты".into());
            return;
        }
        crate::net::background(move || {
            let res = crate::sc::user_playlists(&uid);
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                if c.st.borrow().sc_gen != gen {
                    return;
                }
                let ui = c.ui();
                let app = ui.global::<App>();
                app.set_sc_loading(false);
                match res {
                    Ok(pls) => {
                        if pls.is_empty() {
                            app.set_sc_empty("Плейлистов пока нет".into());
                        }
                        c.st.borrow_mut().sc_playlists = pls.clone();
                        app.set_sc_playlists(c.sc_playlist_model(&pls));
                    }
                    Err(e) => app.set_sc_error(e.into()),
                }
            }));
        });
    }

    pub(super) fn sc_play_wave(self: &Rc<Self>) {
        let gen = {
            let mut st = self.st.borrow_mut();
            st.sc_gen += 1;
            st.sc_gen
        };
        self.toast("Собираю «Мою волну»…");
        let current = self.player.state().track.as_ref().map(|t| t.id.clone());
        crate::net::background(move || {
            let res = crate::sc::wave_tracks(current);
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                if c.st.borrow().sc_gen != gen {
                    return;
                }
                match res {
                    Ok(tracks) => {
                        c.st.borrow_mut().sc_list_tracks = tracks.clone();
                        c.player.send(Cmd::PlayList {
                            source: Source::List { kind: ListKind::Tracks, id: "sc-wave".into(), title: "Моя волна".into() },
                            tracks: tracks.into(),
                            start: 0,
                            selected: true,
                            after: After::Loop,
                        });
                        c.start();
                    }
                    Err(e) => {
                        crate::config::log(format!("SoundCloud: волна не собралась ({e})"));
                        c.toast("Не удалось собрать «Мою волну»");
                    }
                }
            }));
        });
    }

    pub(super) fn sc_play(self: &Rc<Self>, block: i32, index: i32) {
        let tracks = {
            let st = self.st.borrow();
            if block == 0 { st.sc_tracks.clone() } else { st.sc_list_tracks.clone() }
        };
        let i = index.max(0) as usize;
        let Some(t) = tracks.get(i) else { return };
        if self.player.state().track.as_ref().is_some_and(|cur| cur.id == t.id) {
            self.player.send(Cmd::PlayPause);
            return;
        }
        let (src_id, src_title) = if t.id.starts_with("yt:") {
            ("yt", "YouTube Music")
        } else if t.id.starts_with("vk:") {
            ("vk", "VK Музыка")
        } else {
            ("sc", "SoundCloud")
        };
        self.player.send(Cmd::PlayList {
            source: Source::List { kind: ListKind::Tracks, id: src_id.into(), title: src_title.into() },
            tracks: tracks.into(),
            start: i,
            selected: true,
            after: After::Loop,
        });
        self.start();
    }

    pub(super) fn sc_toggle_like(self: &Rc<Self>, t: Track) {
        let is_yt = t.id.starts_with("yt:");
        let is_vk = t.id.starts_with("vk:");
        if !t.id.starts_with("sc:") && !is_yt && !is_vk {
            return;
        }
        let liked = !crate::sc::is_liked(&t.id);
        let weak = self.ui.clone();
        let t = t.clone();
        // Сеть не держим на UI-потоке: лайк может висеть секундами на медленном прокси.
        crate::net::background(move || {
            let (apply, remote): (bool, Result<(), String>) = if is_yt {
                // YouTube Music: не сохраняем локально, если сервер отклонил лайк
                // (иначе «Мне нравится» расходится с аккаунтом и локальные лайки теряются).
                match crate::yt::set_like(&t.id, liked) {
                    Ok(()) => {
                        crate::sc::set_local_like(&t, liked);
                        (true, Ok(()))
                    }
                    Err(e) => (false, Err(e)),
                }
            } else if is_vk {
                // ВКонтакте: «Мне нравится» = «Моя музыка» (audio.add / audio.delete).
                match crate::vk::set_like(&t, liked) {
                    Ok(()) => {
                        crate::sc::set_local_like(&t, liked);
                        (true, Ok(()))
                    }
                    Err(e) => (false, Err(e)),
                }
            } else {
                let r = crate::sc::set_like(&t, liked);
                (true, r)
            };
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                with_ctx(|c| {
                    let app = ui.global::<App>();
                    if !apply {
                        let msg = match &remote {
                            Err(e) if e.contains("400") => "Лайк не сохранён: сессия YouTube истекла — войдите заново".to_string(),
                            Err(e) => format!("Лайк не сохранён: {e}"),
                            Ok(()) => String::new(),
                        };
                        c.toast(msg);
                        if is_vk {
                            c.sc_refresh_account();
                        } else {
                            c.yt_refresh_account();
                        }
                        return;
                    }
                    for model in [app.get_sc_tracks(), app.get_sc_list_tracks()] {
                        for (i, mut row) in model.iter().enumerate() {
                            if row.id == t.id.as_str() && row.liked != liked {
                                row.liked = liked;
                                model.set_row_data(i, row);
                            }
                        }
                    }
                    if app.get_track_id().as_str() == t.id.as_str() {
                        app.set_liked(liked);
                    }
                    match &remote {
                        Err(_) => {
                            let msg = if is_yt {
                                if liked { "Лайк сохранён локально — YouTube Music отклонил запрос" } else { "Убран локально — YouTube Music отклонил запрос" }
                            } else if liked {
                                "Лайк сохранён локально — SoundCloud отклонил запрос"
                            } else {
                                "Убран локально — SoundCloud отклонил запрос"
                            };
                            c.toast(msg);
                        }
                        Ok(()) => {
                            let msg = if liked {
                                if is_vk {
                                    format!("Трек «{}» добавлен в «Мою музыку»", t.title)
                                } else {
                                    format!("Трек «{}» добавлен в «Мне нравится»", t.title)
                                }
                            } else if is_vk {
                                format!("Трек «{}» убран из «Моей музыки»", t.title)
                            } else {
                                format!("Трек «{}» убран из «Мне нравится»", t.title)
                            };
                            c.toast(msg);
                        }
                    }
                    c.sc_refresh_account();
                    // Для YouTube Music список не перезапрашиваем: сервер отдаёт «Мне нравится»
                    // с задержкой и мог бы вернуть старую строку с прежним сердечком.
                    if app.get_page() == Page::ScFavorites && !is_yt {
                        c.sc_load_favorites();
                    } else if app.get_page() == Page::ScPlaylists && is_vk {
                        c.sc_load_playlists();
                    }
                });
            });
        });
    }

    pub(super) fn yt_login(self: &Rc<Self>, browser: String) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_yt_login_busy() {
            return;
        }
        app.set_yt_login_busy(true);
        app.set_yt_account_open(false);
        self.toast(format!("Открыл {browser} — войдите в Google, окно закроется само"));
        crate::net::background(move || {
            let res = crate::yt::login(&browser);
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                let ui = c.ui();
                let app = ui.global::<App>();
                app.set_yt_login_busy(false);
                match res {
                    Ok(name) => {
                        c.yt_refresh_account();
                        c.toast(format!("YouTube Music: вход выполнен ({name})"));
                        if app.get_service() == 2 {
                            match app.get_page() {
                                Page::ScPlaylists => c.sc_load_playlists(),
                                Page::ScFavorites => c.sc_load_favorites(),
                                _ => {}
                            }
                        }
                    }
                    Err(e) => c.toast(format!("YouTube Music: {e}")),
                }
            }));
        });
    }

    pub(super) fn yt_logout(self: &Rc<Self>) {
        crate::yt::logout();
        self.yt_refresh_account();
        let ui = self.ui();
        let app = ui.global::<App>();
        self.toast("Вы вышли из YouTube Music");
        if app.get_service() == 2 {
            match app.get_page() {
                Page::ScPlaylists => self.sc_load_playlists(),
                Page::ScFavorites => self.sc_load_favorites(),
                _ => {}
            }
        }
    }

    pub(super) fn sc_retry(self: &Rc<Self>) {
        let req = self.st.borrow().sc_retry.clone();
        match req {
            Some((0, text)) => self.sc_run_search(text),
            Some((1, id)) => self.sc_load_artist(id),
            Some((2, id)) => self.sc_load_playlist(id),
            Some((3, _)) => self.sc_load_favorites(),
            Some((4, _)) => self.sc_load_playlists(),
            _ => {}
        }
    }

    pub(super) fn sc_login(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_sc_login_busy() {
            return;
        }
        if app.get_service() == 3 {
            self.sc_login_vk();
            return;
        }
        app.set_sc_login_busy(true);
        app.set_sc_login_error(SharedString::new());
        crate::net::background(move || {
            let res = crate::sc::login();
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                let ui = c.ui();
                let app = ui.global::<App>();
                app.set_sc_login_busy(false);
                match res {
                    Ok(()) => {
                        c.sc_refresh_account();
                        c.toast("SoundCloud подключён");
                        c.navigate(Page::ScHome, None, true);
                    }
                    Err(e) if !crate::sc::is_logged_in() => app.set_sc_login_error(e.into()),
                    Err(_) => {}
                }
            }));
        });
    }

    /// Вход ВКонтакте по QR-коду VK ID (как в Meridius): begin_login → опрос каждые 3 с →
    /// при защите входа ждём 6-значный код из приложения → web_token.
    fn sc_login_vk(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_sc_login_busy(true);
        app.set_sc_login_error(SharedString::new());
        app.set_sc_login_code_required(false);
        app.set_sc_login_code(SharedString::new());
        app.set_sc_login_status(SharedString::from("Готовим QR-код…"));
        crate::net::background(move || {
            let (gen, url) = match crate::vk::begin_login() {
                Ok(v) => v,
                Err(e) => {
                    let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                        let ui = c.ui();
                        let app = ui.global::<App>();
                        app.set_sc_login_busy(false);
                        app.set_sc_login_status(SharedString::new());
                        app.set_sc_login_error(e.into());
                    }));
                    return;
                }
            };
            let qr = vk_qr_image(&url);
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                let ui = c.ui();
                let app = ui.global::<App>();
                if let Some(buf) = qr {
                    app.set_sc_login_qr(slint::Image::from_rgba8(buf));
                }
                app.set_sc_login_status(SharedString::from("Отсканируйте QR-код приложением ВКонтакте"));
            }));
            let mut code_shown = false;
            loop {
                if !crate::vk::is_pending(gen) {
                    let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                        let ui = c.ui();
                        let app = ui.global::<App>();
                        app.set_sc_login_busy(false);
                        app.set_sc_login_code_required(false);
                        app.set_sc_login_status(SharedString::new());
                    }));
                    return;
                }
                match crate::vk::poll_login(gen) {
                    Ok(crate::vk::LoginPoll::Waiting) => {
                        std::thread::sleep(Duration::from_millis(3000));
                    }
                    Ok(crate::vk::LoginPoll::CodeRequired) => {
                        if !code_shown {
                            code_shown = true;
                            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                                let ui = c.ui();
                                let app = ui.global::<App>();
                                app.set_sc_login_code_required(true);
                                app.set_sc_login_status(SharedString::from(
                                    "Введите код подтверждения из приложения ВКонтакте",
                                ));
                            }));
                        }
                        match crate::vk::wait_code(gen, Duration::from_secs(120)) {
                            Some(code) => {
                                code_shown = false;
                                match crate::vk::validate_code(gen, &code) {
                                    Ok(()) => {
                                        let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                                            let ui = c.ui();
                                            let app = ui.global::<App>();
                                            app.set_sc_login_code_required(false);
                                            app.set_sc_login_code(SharedString::new());
                                            app.set_sc_login_status(SharedString::from("Код принят, подтверждаем вход…"));
                                        }));
                                    }
                                    Err(e) => {
                                        let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                                            let ui = c.ui();
                                            let app = ui.global::<App>();
                                            app.set_sc_login_code(SharedString::new());
                                            app.set_sc_login_error(e.into());
                                        }));
                                    }
                                }
                            }
                            None => {
                                if crate::vk::is_pending(gen) {
                                    crate::vk::cancel_login();
                                }
                            }
                        }
                    }
                    Ok(crate::vk::LoginPoll::Done) => {
                        let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                            let ui = c.ui();
                            let app = ui.global::<App>();
                            app.set_sc_login_busy(false);
                            app.set_sc_login_code_required(false);
                            app.set_sc_login_status(SharedString::new());
                            c.sc_refresh_account();
                            c.toast("ВКонтакте подключён");
                            c.navigate(Page::ScPlaylists, None, true);
                        }));
                        return;
                    }
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                            let ui = c.ui();
                            let app = ui.global::<App>();
                            app.set_sc_login_busy(false);
                            app.set_sc_login_code_required(false);
                            app.set_sc_login_status(SharedString::new());
                            app.set_sc_login_error(e.into());
                        }));
                        return;
                    }
                }
            }
        });
    }

    pub(super) fn sc_submit_login_code(self: &Rc<Self>, code: &str) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_service() != 3 {
            return;
        }
        let code: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
        if code.is_empty() {
            app.set_sc_login_error(SharedString::from("Введите код подтверждения"));
            return;
        }
        app.set_sc_login_error(SharedString::new());
        if !crate::vk::submit_code_current(&code) {
            app.set_sc_login_error(SharedString::from("Вход уже не ожидается — нажмите «Войти» заново"));
        }
    }

    pub(super) fn sc_login_with_url(self: &Rc<Self>, url: &str) {
        if self.ui().global::<App>().get_service() == 3 {
            return;
        }
        let url = url.trim().to_string();
        if url.is_empty() {
            return;
        }
        let ui = self.ui();
        let app = ui.global::<App>();
        // Ручная ссылка работает и пока ждём буфер обмена: вход по ней отменяет ожидание.
        app.set_sc_login_busy(true);
        app.set_sc_login_error(SharedString::new());
        crate::net::background(move || {
            let res = crate::sc::login_with_url(&url);
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                let ui = c.ui();
                let app = ui.global::<App>();
                app.set_sc_login_busy(false);
                match res {
                    Ok(()) => {
                        app.set_sc_login_url(SharedString::new());
                        c.sc_refresh_account();
                        c.toast("SoundCloud подключён");
                        c.navigate(Page::ScHome, None, true);
                    }
                    Err(e) if !crate::sc::is_logged_in() => app.set_sc_login_error(e.into()),
                    Err(_) => {}
                }
            }));
        });
    }

    pub(super) fn sc_logout(self: &Rc<Self>) {
        let is_vk = self.ui().global::<App>().get_service() == 3;
        if is_vk {
            crate::vk::logout();
        } else {
            crate::sc::logout();
        }
        self.sc_refresh_account();
        self.toast(if is_vk { "Вы вышли из ВКонтакте" } else { "Вы вышли из SoundCloud" });
        if self.ui().global::<App>().get_page() == Page::ScFavorites {
            self.sc_load_favorites();
        } else if self.ui().global::<App>().get_page() == Page::ScPlaylists {
            self.sc_load_playlists();
        } else if self.ui().global::<App>().get_page() == Page::ScSettings {
            self.sc_load_settings();
        }
    }

    pub(super) fn sc_load_settings(self: &Rc<Self>) {
        let (bytes, files) = crate::sc::cache_info();
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_sc_has_cache(files > 0);
        app.set_sc_economy(crate::sc::economy());
        let info = if files == 0 {
            "Кэш пуст".to_string()
        } else {
            let mb = bytes as f64 / (1024.0 * 1024.0);
            format!("{} · {:.1} МБ", plural(files as u64, "трек", "трека", "треков"), mb)
        };
        app.set_sc_cache_info(info.into());
        app.set_yt_tools_installed(crate::tools::installed());
        app.set_sc_profile_stats(SharedString::new());
        // Счётчики профиля SC/VK (треки · плейлисты) — в фоне, чтобы не тормозить открытие настроек.
        let svc = app.get_service();
        if svc == 1 || svc == 3 {
            let weak = self.ui.clone();
            crate::net::background(move || {
                let stats = match svc {
                    3 => {
                        let tracks = crate::vk::my_music().map(|t| t.len()).unwrap_or(0);
                        let pls = crate::vk::playlists().map(|p| p.len()).unwrap_or(0);
                        let mut parts: Vec<String> = Vec::new();
                        if tracks > 0 {
                            parts.push(plural(tracks as u64, "трек", "трека", "треков"));
                        }
                        if pls > 0 {
                            parts.push(plural(pls as u64, "плейлист", "плейлиста", "плейлистов"));
                        }
                        parts.join(" · ")
                    }
                    _ => crate::sc::me()
                        .map(|u| {
                            let mut parts: Vec<String> = Vec::new();
                            if u.track_count > 0 {
                                parts.push(plural(u.track_count, "трек", "трека", "треков"));
                            }
                            if u.playlist_count > 0 {
                                parts.push(plural(u.playlist_count as u64, "плейлист", "плейлиста", "плейлистов"));
                            }
                            if u.followers > 0 {
                                parts.push(plural(u.followers, "подписчик", "подписчика", "подписчиков"));
                            }
                            parts.join(" · ")
                        })
                        .unwrap_or_default(),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        let app = ui.global::<App>();
                        if app.get_service() == svc {
                            app.set_sc_profile_stats(stats.into());
                        }
                    }
                });
            });
        }
    }

    pub(super) fn sc_clear_cache(self: &Rc<Self>) {
        crate::sc::clear_cache();
        self.sc_load_settings();
        self.toast("Кэш треков очищен");
    }

    pub(super) fn sc_set_economy(self: &Rc<Self>, on: bool) {
        crate::sc::set_economy(on);
        self.ui().global::<App>().set_sc_economy(on);
        self.toast(if on { "Режим экономии трафика включён" } else { "Качество потока: лучшее" });
    }

    pub(super) fn sc_clear_history(self: &Rc<Self>) {
        crate::sc::history_clear();
        self.sc_load_history();
    }

    pub(super) fn set_service_enabled(self: &Rc<Self>, svc: i32, on: bool) {
        if !(0..=3).contains(&svc) {
            return;
        }
        let count_enabled = {
            let st = self.st.borrow();
            [st.cfg.service_yandex, st.cfg.service_soundcloud, st.cfg.service_youtube, st.cfg.service_vk].iter().filter(|x| **x).count()
        };
        {
            let mut st = self.st.borrow_mut();
            if !on && st.cfg.service_enabled(svc) && count_enabled <= 1 {
                drop(st);
                self.toast("Должен остаться хотя бы один сервис");
                return;
            }
            match svc {
                0 => st.cfg.service_yandex = on,
                1 => st.cfg.service_soundcloud = on,
                2 => st.cfg.service_youtube = on,
                _ => st.cfg.service_vk = on,
            }
            st.cfg.services_initialized = true;
            st.cfg.save();
            let _ = crate::config::log(format!(
                "Настройки: сервис {svc} {}",
                if on { "включён" } else { "отключён" }
            ));
        }
        let cfg = self.st.borrow().cfg.clone();
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_service_yandex_enabled(cfg.service_yandex);
        app.set_service_soundcloud_enabled(cfg.service_soundcloud);
        app.set_service_youtube_enabled(cfg.service_youtube);
        app.set_service_vk_enabled(cfg.service_vk);
        let current = app.get_service();
        if !cfg.service_enabled(current) {
            let target = (0..=3).find(|&s| s != current && cfg.service_enabled(s)).unwrap_or(current);
            if target == 0 && self.st.borrow().uid.is_empty() {
                app.set_service(0);
                crate::sc::set_last_service(0);
                self.show_login_chooser();
            } else {
                self.service(target);
            }
        }
        if svc == 2 && on && !crate::tools::installed() {
            self.toast("YouTube Music: утилиты не установлены — откройте «Настройки YouTube Music» и нажмите «Установить с GitHub»");
        }
    }

    pub(super) fn yt_install_tools(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_yt_tools_busy() {
            return;
        }
        app.set_yt_tools_busy(true);
        self.toast("Загружаю утилиты YouTube Music с GitHub (около 53 МБ)…");
        crate::net::background(move || {
            let res = crate::tools::install_from_github();
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| {
                let ui = c.ui();
                let app = ui.global::<App>();
                app.set_yt_tools_busy(false);
                app.set_yt_tools_installed(crate::tools::installed());
                match res {
                    Ok(()) => c.toast("Утилиты YouTube Music установлены"),
                    Err(e) => {
                        let _ = crate::config::log(format!("YouTube Music: не удалось установить утилиты: {e}"));
                        c.toast(format!("Не удалось установить утилиты: {e}"));
                    }
                }
            }));
        });
    }

    pub(super) fn yt_set_connection(self: &Rc<Self>, mode: String) {
        let mode = match mode.as_str() {
            "direct" | "proxy" => mode,
            _ => "auto".to_string(),
        };
        let proxy = {
            let mut st = self.st.borrow_mut();
            st.cfg.yt_connection_mode = mode.clone();
            st.cfg.save();
            st.cfg.yt_proxy_url.clone()
        };
        crate::yt::set_connection(&mode, &proxy);
        self.ui().global::<App>().set_yt_connection_mode(mode.clone().into());
        let _ = crate::config::log(format!("YouTube Music: подключение — {mode}"));
        self.toast(match mode.as_str() {
            "direct" => "YouTube Music: только напрямую",
            "proxy" => "YouTube Music: через прокси",
            _ => "YouTube Music: автоматически",
        });
    }

    pub(super) fn yt_set_proxy_url(self: &Rc<Self>, url: String) {
        let url = url.trim();
        let url = if url.is_empty() {
            crate::yt::LOCAL_PROXY.to_string()
        } else if url.contains("://") {
            url.to_string()
        } else {
            format!("http://{url}")
        };
        let mode = {
            let mut st = self.st.borrow_mut();
            st.cfg.yt_proxy_url = url.clone();
            st.cfg.save();
            st.cfg.yt_connection_mode.clone()
        };
        crate::yt::set_connection(&mode, &url);
        self.ui().global::<App>().set_yt_proxy_url(url.clone().into());
        let _ = crate::config::log(format!("YouTube Music: адрес прокси — {url}"));
        self.toast("Адрес прокси сохранён");
    }
}

/// QR-код ссылки входа VK ID → пиксели для Slint (поле 2 модуля). Сам `slint::Image`
/// создаётся в потоке UI, поэтому отдаём буфер пикселей.
fn vk_qr_image(url: &str) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let qr = qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::M).ok()?;
    let n = qr.width();
    let quiet = 2usize;
    let total = n + quiet * 2;
    let scale = (180 + total - 1) / total;
    let size = (total * scale) as u32;
    let colors = qr.to_colors();
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(size, size);
    let slice = buf.make_mut_slice();
    slice.fill(slint::Rgba8Pixel { r: 255, g: 255, b: 255, a: 255 });
    let dark = slint::Rgba8Pixel { r: 0, g: 0, b: 0, a: 255 };
    for y in 0..n {
        for x in 0..n {
            if colors[y * n + x] == qrcode::Color::Dark {
                for dy in 0..scale {
                    let py = (quiet + y) * scale + dy;
                    for dx in 0..scale {
                        let px = (quiet + x) * scale + dx;
                        slice[py * size as usize + px] = dark;
                    }
                }
            }
        }
    }
    Some(buf)
}

pub(super) fn register(app: &App) {
    app.on_service_select(|svc| with_ctx(|c| c.service(svc)));
    app.on_set_service_enabled(|svc, on| with_ctx(|c| c.set_service_enabled(svc, on)));
    app.on_yt_set_connection(|mode| with_ctx(|c| c.yt_set_connection(mode.to_string())));
    app.on_yt_set_proxy_url(|url| with_ctx(|c| c.yt_set_proxy_url(url.to_string())));
    app.on_yt_install_tools(|| with_ctx(|c| c.yt_install_tools()));
    app.on_sc_open_home(|| with_ctx(|c| {
        if matches!(c.ui().global::<App>().get_service(), 2 | 3) {
            c.navigate(Page::ScPlaylists, None, true);
        } else {
            c.navigate(Page::ScHome, None, true);
        }
    }));
    app.on_sc_open_search(|| with_ctx(|c| {
        let q = c.st.borrow().sc_query.clone();
        if c.ui().global::<App>().get_page() != Page::ScSearch {
            c.navigate(Page::ScSearch, None, true);
        }
        if !q.trim().is_empty() {
            c.sc_run_search(q);
        }
    }));
    app.on_sc_open_favorites(|| with_ctx(|c| {
        c.ui().global::<App>().set_sc_list_query(SharedString::new());
        c.navigate(Page::ScFavorites, None, true);
    }));
    app.on_sc_list_search(|text| with_ctx(|c| c.sc_list_search(text.as_str())));
    app.on_sc_open_history(|| with_ctx(|c| c.navigate(Page::ScHistory, None, true)));
    app.on_sc_open_playlists(|| with_ctx(|c| c.navigate(Page::ScPlaylists, None, true)));
    app.on_sc_open_settings(|| with_ctx(|c| c.navigate(Page::ScSettings, None, true)));
    app.on_sc_clear_cache(|| with_ctx(|c| c.sc_clear_cache()));
    app.on_sc_set_economy(|on| with_ctx(|c| c.sc_set_economy(on)));
    app.on_sc_wave(|| with_ctx(|c| c.sc_play_wave()));
    app.on_sc_search_edited(|text| with_ctx(|c| c.sc_search_edited(text.to_string())));
    app.on_sc_search_submitted(|text| with_ctx(|c| c.sc_submit(text.to_string())));
    app.on_sc_genre(|g| with_ctx(|c| c.sc_submit(g.to_string())));
    app.on_sc_tab_select(|i| with_ctx(|c| c.ui().global::<App>().set_sc_tab(i.clamp(0, 3))));
    app.on_sc_open_artist(|id| with_ctx(|c| c.navigate(Page::ScArtist, Some(id.to_string()), true)));
    app.on_sc_open_playlist(|id| with_ctx(|c| c.navigate(Page::ScPlaylist, Some(id.to_string()), true)));
    app.on_sc_play(|block, i| with_ctx(|c| c.sc_play(block, i)));
    app.on_sc_like(|block, i| {
        with_ctx(|c| {
            let idx = i.max(0) as usize;
            let t = {
                let st = c.st.borrow();
                if block == 0 { st.sc_tracks.get(idx).cloned() } else { st.sc_list_tracks.get(idx).cloned() }
            };
            if let Some(t) = t {
                c.sc_toggle_like(t);
            }
        })
    });
    app.on_sc_open_track(|block, i| with_ctx(|c| c.sc_play(block, i)));
    app.on_sc_login(|| with_ctx(|c| c.sc_login()));
    app.on_sc_login_link(|url| with_ctx(|c| c.sc_login_with_url(url.as_str())));
    app.on_sc_login_code_submit(|code| with_ctx(|c| c.sc_submit_login_code(code.as_str())));
    app.on_sc_logout(|| with_ctx(|c| c.sc_logout()));
    app.on_yt_login(|browser| with_ctx(|c| c.yt_login(browser.to_string())));
    app.on_yt_logout(|| with_ctx(|c| c.yt_logout()));
    app.on_sc_clear_history(|| with_ctx(|c| c.sc_clear_history()));
    app.on_sc_retry(|| with_ctx(|c| c.sc_retry()));
    app.on_sc_account_toggle(|| with_ctx(|c| {
        let ui = c.ui();
        let app = ui.global::<App>();
        app.set_sc_account_open(!app.get_sc_account_open());
    }));
}

/// Русская форма числительного: 1 трек, 2 трека, 5 треков.
fn plural(n: u64, one: &str, few: &str, many: &str) -> String {
    let n10 = n % 10;
    let n100 = n % 100;
    let word = if n10 == 1 && n100 != 11 {
        one
    } else if (2..=4).contains(&n10) && !(12..=14).contains(&n100) {
        few
    } else {
        many
    };
    format!("{n} {word}")
}
