//! SoundCloud desktop client (egui).
//!
//! Layout: top bar (search + login), left sidebar (queue), central content
//! (search results / account), bottom player bar.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod hls;
mod settings;
mod tray;

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use audio::AudioEngine;
use eframe::egui;
use egui::{Align, Color32, ColorImage, Layout, RichText, TextureHandle, TextureOptions, Vec2};
use egui_extras::install_image_loaders;
use sc_api::auth;
use sc_api::models::{Page, SearchItem, Track, User};
use sc_api::stream::StreamInfo;
use sc_api::{ResourceId, SoundCloudClient, StreamKind};

// ---------- background task plumbing ----------

/// All API calls go through this shared client (it is `Clone` and holds the
/// token + track cache behind locks).
fn spawn_client<T: Send + 'static>(
    ctx: egui::Context,
    tx: mpsc::Sender<Msg>,
    client: Arc<SoundCloudClient>,
    f: impl FnOnce(&SoundCloudClient) -> Result<T, String> + Send + 'static,
    wrap: impl FnOnce(Result<T, String>) -> Msg + Send + 'static,
) {
    std::thread::spawn(move || {
        let res = f(&client);
        let _ = tx.send(wrap(res));
        ctx.request_repaint();
    });
}

/// Generic blocking HTTP GET (covers, file downloads).
fn http_get(url: &str, timeout_secs: u64) -> Result<Vec<u8>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client.get(url).send().map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    Ok(resp.bytes().map_err(|e| e.to_string())?.to_vec())
}

// ---------- messages from background threads ----------

#[allow(clippy::large_enum_variant)]
enum Msg {
    Search(Result<Page<SearchItem>, String>),
    SearchMore(Result<Page<SearchItem>, String>),
    Stream {
        track: Track,
        res: Result<StreamInfo, String>,
    },
    Cover {
        url: String,
        bytes: Result<Vec<u8>, String>,
    },
    LoginResult(Result<String, String>),
    History(Result<Vec<Track>, String>),
    Profile(Result<User, String>),
    Download(Result<String, String>),
    /// First page of an opened collection (playlist or user tracks).
    Detail(Result<Page<Track>, String>),
    /// Next page of an opened collection.
    DetailMore(Result<Page<Track>, String>),
    /// Result of a like/repost action on a track.
    Action {
        what: &'static str,
        res: Result<(), String>,
    },
    /// Tray-menu or media-key action: "toggle" | "next" | "prev" | "quit".
    Tray(&'static str),
    /// Current like/repost state of a track for the logged-in user.
    LikeState {
        track_id: u64,
        res: Result<(bool, bool), String>,
    },
    /// Comments loaded for the open comment panel.
    Comments(Result<Vec<serde_json::Value>, String>),
    /// Result of posting a comment.
    CommentPosted(Result<u64, String>),
}

/// Repeat modes for the play queue.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RepeatMode {
    Off,
    All,
    One,
}

impl RepeatMode {
    fn from_str(s: &str) -> Self {
        match s {
            "all" => RepeatMode::All,
            "one" => RepeatMode::One,
            _ => RepeatMode::Off,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            RepeatMode::Off => "off",
            RepeatMode::All => "all",
            RepeatMode::One => "one",
        }
    }
    fn next(self) -> Self {
        match self {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        }
    }
    fn label(self) -> &'static str {
        match self {
            RepeatMode::Off => "🔁",
            RepeatMode::All => "🔁✓",
            RepeatMode::One => "🔂",
        }
    }
}

/// An opened playlist / user track list shown in the central panel.
#[derive(Clone)]
struct Collection {
    title: String,
    subtitle: String,
    tracks: Vec<Track>,
    next: Option<String>,
    loading: bool,
}

// ---------- app state ----------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Search,
    Account,
}

struct App {
    client: Arc<SoundCloudClient>,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    tab: Tab,

    // search
    query: String,
    kind: String, // "" | tracks | users | playlists
    results: Vec<SearchItem>,
    next_page: Option<String>,
    searching: bool,
    error: Option<String>,

    // player
    audio: AudioEngine,
    queue: Vec<Track>,
    queue_pos: usize,
    shuffle: bool,
    repeat: RepeatMode,
    /// xorshift state for shuffle picks (no extra dependency needed).
    rng: u64,
    current: Option<Track>,
    stream: Option<StreamInfo>,
    loading_stream: bool,

    // auth
    token: String,
    logged_in: bool,
    login_status: Option<String>,
    login_waiting: bool,

    // profile / history
    me: Option<User>,
    history: Vec<Track>,
    history_loading: bool,

    // opened playlist/user collection
    detail: Option<Collection>,

    // cover art
    covers: HashMap<String, TextureHandle>,
    covers_pending: Vec<String>,

    // downloads
    downloading: bool,
    download_status: Option<String>,
    action_status: Option<String>,
    /// track id -> (liked, reposted) for the logged-in user.
    like_state: HashMap<u64, (bool, bool)>,
    /// Track whose comment panel is open.
    comments_for: Option<Track>,
    comments: Vec<serde_json::Value>,
    comments_loading: bool,
    comment_text: String,
    /// Latest viewport size, persisted on exit.
    win_size: Option<[u32; 2]>,

    theme_light: bool,
    /// "Remember me": persist the OAuth token and restore it on next launch.
    remember_session: bool,
    first_frame: bool,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            | 1;
        install_image_loaders(&cc.egui_ctx);
        let (tx, rx) = mpsc::channel();
        let saved = settings::Settings::load();
        let shuffle = saved.shuffle;
        let repeat = RepeatMode::from_str(&saved.repeat);
        let restored = saved.remember_session && !saved.token.is_empty();
        let client = Arc::new(SoundCloudClient::default());
        if restored {
            client.set_token(Some(saved.token.clone()));
        }
        let mut engine = AudioEngine::new();
        engine.set_volume(saved.volume);
        tray::spawn(tx.clone());
        Self {
            client,
            tx,
            rx,
            tab: Tab::Search,
            query: String::new(),
            kind: String::new(),
            results: Vec::new(),
            next_page: None,
            searching: false,
            error: None,
            audio: engine,
            queue: Vec::new(),
            queue_pos: 0,
            shuffle,
            repeat,
            rng: seed,
            current: None,
            stream: None,
            loading_stream: false,
            token: if restored { saved.token.clone() } else { String::new() },
            logged_in: restored,
            login_status: None,
            login_waiting: false,
            me: None,
            history: Vec::new(),
            history_loading: false,
            detail: None,
            covers: HashMap::new(),
            covers_pending: Vec::new(),
            downloading: false,
            download_status: None,
            action_status: None,
            like_state: HashMap::new(),
            comments_for: None,
            comments: Vec::new(),
            comments_loading: false,
            comment_text: String::new(),
            win_size: saved.window,
            theme_light: saved.theme_light,
            remember_session: saved.remember_session,
            first_frame: true,
        }
    }

    /// Persist the small bits of state that should survive a restart.
    fn save_settings(&self) {
        let remember = self.remember_session;
        let s = settings::Settings {
            theme_light: self.theme_light,
            volume: self.audio.volume(),
            token: if remember {
                self.token.clone()
            } else {
                String::new()
            },
            remember_session: remember,
            shuffle: self.shuffle,
            repeat: self.repeat.as_str().to_string(),
            window: self.win_size,
        };
        s.save();
    }

    fn apply_theme(&self, ctx: &egui::Context) {
        ctx.set_theme(if self.theme_light {
            egui::ThemePreference::Light
        } else {
            egui::ThemePreference::Dark
        });
    }

    // ----- actions -----

    fn start_search(&mut self, ctx: &egui::Context) {
        let q = self.query.trim().to_string();
        if q.is_empty() {
            return;
        }
        self.searching = true;
        self.error = None;
        self.results.clear();
        self.next_page = None;
        let kind = if self.kind.is_empty() {
            None
        } else {
            Some(self.kind.clone())
        };
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            self.client.clone(),
            move |c| {
                c.search_page(&q, kind.as_deref(), Some(30), None)
                    .map_err(|e| e.to_string())
            },
            Msg::Search,
        );
    }

    /// Load the personalized feed into the results list.
    fn start_feed(&mut self, ctx: &egui::Context) {
        self.searching = true;
        self.error = None;
        self.results.clear();
        self.next_page = None;
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            self.client.clone(),
            |c| c.feed_page(Some(30)).map_err(|e| e.to_string()),
            Msg::Search,
        );
    }

    fn load_more(&mut self, ctx: &egui::Context) {
        let Some(next) = self.next_page.clone() else {
            return;
        };
        if self.searching {
            return;
        }
        self.searching = true;
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            self.client.clone(),
            move |c| c.next_page::<SearchItem>(&next).map_err(|e| e.to_string()),
            Msg::SearchMore,
        );
    }

    /// Play `track` with `queue` as the playlist (queue_pos set to its index).
    fn play_track(&mut self, ctx: &egui::Context, track: Track, queue: Vec<Track>) {
        self.queue = queue;
        self.queue_pos = self
            .queue
            .iter()
            .position(|t| t.track.id == track.track.id)
            .unwrap_or(0);
        self.current = Some(track.clone());
        self.stream = None;
        self.loading_stream = true;
        self.audio.clear_error();
        let id = track.track.id;
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            self.client.clone(),
            move |c| {
                let full = c.get_track(ResourceId::Id(id)).map_err(|e| e.to_string())?;
                let info = c.stream_info_for_track(&full).map_err(|e| e.to_string())?;
                Ok((full, info))
            },
            |res| match res {
                Ok((full, info)) => Msg::Stream {
                    track: full,
                    res: Ok(info),
                },
                Err(e) => Msg::Stream {
                    track: Track::default(),
                    res: Err(e),
                },
            },
        );
    }

    fn open_playlist(&mut self, ctx: &egui::Context, p: &sc_api::models::Playlist) {
        let (title, subtitle) = (
            p.title.clone(),
            format!(
                "{} · {} треков",
                p.user
                    .as_ref()
                    .and_then(|u| u.username.clone())
                    .unwrap_or_default(),
                p.track_count.unwrap_or(0)
            ),
        );
        self.detail = Some(Collection {
            title,
            subtitle,
            tracks: Vec::new(),
            next: None,
            loading: true,
        });
        let id = p.id;
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            self.client.clone(),
            move |c| c.playlist_tracks(ResourceId::Id(id)).map_err(|e| e.to_string()),
            |res| Msg::Detail(res.map(|tracks| Page { items: tracks, next: None })),
        );
    }

    fn open_user(&mut self, ctx: &egui::Context, u: &User) {
        let username = u.basic.username.clone().unwrap_or_default();
        if username.is_empty() {
            return;
        }
        let title = format!(
            "{} (@{})",
            u.basic.full_name.clone().unwrap_or_else(|| username.clone()),
            username
        );
        self.detail = Some(Collection {
            title,
            subtitle: format!(
                "{} треков · {} подписчиков",
                u.track_count.unwrap_or(0),
                u.followers_count.unwrap_or(0)
            ),
            tracks: Vec::new(),
            next: None,
            loading: true,
        });
        // Prefer the numeric id (saves a `/resolve` round-trip when the
        // search result already carries one).
        let res_id = match u.basic.id {
            Some(id) => ResourceId::Id(id),
            None => ResourceId::Url(format!("https://soundcloud.com/{username}")),
        };
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            self.client.clone(),
            move |c| {
                c.user_tracks_page(res_id, Some(50), None)
                    .map_err(|e| e.to_string())
            },
            Msg::Detail,
        );
    }

    fn load_more_detail(&mut self, ctx: &egui::Context) {
        let Some(next) = self.detail.as_ref().and_then(|d| d.next.clone()) else {
            return;
        };
        if self.detail.as_ref().map(|d| d.loading).unwrap_or(true) {
            return;
        }
        if let Some(d) = self.detail.as_mut() {
            d.loading = true;
        }
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            self.client.clone(),
            move |c| c.next_page::<Track>(&next).map_err(|e| e.to_string()),
            Msg::DetailMore,
        );
    }

    fn play_from_queue(&mut self, ctx: &egui::Context, idx: usize) {
        if let Some(t) = self.queue.get(idx).cloned() {
            self.queue_pos = idx;
            self.play_track(ctx, t, self.queue.clone());
        }
    }

    fn rand_index(&mut self, modulo: usize) -> usize {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        (x % modulo as u64) as usize
    }

    /// Random queue index different from `avoid` (queue must be non-empty).
    fn random_other(&mut self, avoid: usize) -> usize {
        if self.queue.len() <= 1 {
            return 0;
        }
        loop {
            let i = self.rand_index(self.queue.len());
            if i != avoid {
                return i;
            }
        }
    }

    /// Index to play next, or `None` when the queue should stop.
    fn pick_next(&mut self, auto: bool) -> Option<usize> {
        if self.queue.is_empty() {
            return None;
        }
        if auto && self.repeat == RepeatMode::One {
            return Some(self.queue_pos.min(self.queue.len() - 1));
        }
        if self.shuffle {
            if !auto || self.repeat == RepeatMode::All {
                return Some(self.random_other(self.queue_pos));
            }
            return if self.queue_pos + 1 < self.queue.len() {
                Some(self.random_other(self.queue_pos))
            } else {
                None
            };
        }
        if self.queue_pos + 1 < self.queue.len() {
            Some(self.queue_pos + 1)
        } else if !auto || self.repeat == RepeatMode::All {
            Some(0)
        } else {
            None
        }
    }

    fn next_track(&mut self, ctx: &egui::Context) {
        if let Some(i) = self.pick_next(false) {
            self.play_from_queue(ctx, i);
        }
    }

    fn prev_track(&mut self, ctx: &egui::Context) {
        if self.queue.is_empty() {
            return;
        }
        let prev = if self.shuffle {
            self.random_other(self.queue_pos)
        } else if self.queue_pos == 0 {
            self.queue.len() - 1
        } else {
            self.queue_pos - 1
        };
        self.play_from_queue(ctx, prev);
    }

    fn fetch_profile(&mut self, ctx: &egui::Context) {
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            self.client.clone(),
            |c| c.me().map_err(|e| e.to_string()),
            Msg::Profile,
        );
    }

    fn fetch_history(&mut self, ctx: &egui::Context) {
        self.history_loading = true;
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            self.client.clone(),
            |c| {
                let items = c.my_history(Some(30), None).map_err(|e| e.to_string())?;
                let mut tracks = Vec::new();
                for raw in items {
                    let tv = raw.get("track").cloned().unwrap_or(raw);
                    if let Ok(t) = serde_json::from_value::<Track>(tv) {
                        if t.track.id != 0 {
                            tracks.push(t);
                        }
                    }
                }
                Ok(tracks)
            },
            Msg::History,
        );
    }

    fn request_cover(&mut self, ctx: &egui::Context, url: &str) {
        if url.is_empty()
            || self.covers.contains_key(url)
            || self.covers_pending.iter().any(|u| u == url)
        {
            return;
        }
        self.covers_pending.push(url.to_string());
        let u = url.to_string();
        let u2 = url.to_string();
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            self.client.clone(),
            move |_| http_get(&u, 20),
            move |bytes| Msg::Cover { url: u2, bytes },
        );
    }

    fn start_login(&mut self, ctx: &egui::Context) {
        let client_id = SoundCloudClient::resolve_client_id()
            .unwrap_or_else(|_| "7TU25ksePHAUljYcNwlDpH2HcSuW6ILQ".to_string());
        let pkce = auth::new_pkce();
        let url = auth::authorize_url(&client_id, auth::REDIRECT_URI, &pkce);
        self.login_status = Some("Открываем браузер…".into());
        self.login_waiting = true;
        let _ = webbrowser::open(&url);
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            let res: Result<String, String> = (|| {
                let cb = auth::wait_for_callback(17422, &pkce.state, Duration::from_secs(300))
                    .map_err(|e| e.to_string())?;
                let (code, _state) = auth::parse_callback(&cb)?;
                let tok =
                    auth::exchange_code(&client_id, &code, &pkce.verifier, auth::REDIRECT_URI)
                        .map_err(|e| e.to_string())?;
                Ok(tok.access_token)
            })();
            let _ = tx.send(Msg::LoginResult(res));
            ctx2.request_repaint();
        });
    }

    fn download_current(&mut self, ctx: &egui::Context) {
        let Some(stream) = self.stream.clone() else {
            return;
        };
        if stream.url.is_empty() || self.downloading {
            return;
        }
        let title = self
            .current
            .as_ref()
            .map(|t| sanitize(&t.track.title))
            .unwrap_or_else(|| "track".into());
        let Some(path) = rfd::FileDialog::new()
            .set_file_name(format!("{title}.mp3"))
            .add_filter("Audio", &["mp3", "m4a", "wav"])
            .save_file()
        else {
            return;
        };
        self.downloading = true;
        self.download_status = Some("Скачивание…".into());
        let dest = path.clone();
        let url = stream.url.clone();
        let kind = stream.kind;
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            self.client.clone(),
            move |_| {
                let dest_str = dest.to_string_lossy().to_string();
                // HLS: fetch the segments with reqwest first (see hls.rs) and
                // let ffmpeg decode the local playlist; progressive: ffmpeg
                // reads the mp3 directly.
                if kind == StreamKind::Hls {
                    hls::download_to_file(&url, &dest_str)?;
                } else {
                    // Progressive: a plain mp3 file, fetch it with reqwest.
                    let bytes = http_get(&url, 120)?;
                    std::fs::write(&dest_str, &bytes).map_err(|e| e.to_string())?;
                }
                Ok(dest_str)
            },
            Msg::Download,
        );
    }

    fn handle_msg(&mut self, ctx: &egui::Context, msg: Msg) {
        match msg {
            Msg::Search(res) => {
                self.searching = false;
                match res {
                    Ok(page) => {
                        self.results = page.items;
                        self.next_page = page.next;
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            Msg::SearchMore(res) => {
                self.searching = false;
                match res {
                    Ok(page) => {
                        self.results.extend(page.items);
                        self.next_page = page.next;
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            Msg::Stream { track, res } => {
                self.loading_stream = false;
                match res {
                    Ok(info) => {
                        if !track.track.title.is_empty() {
                            self.current = Some(track);
                        }
                        if info.kind == StreamKind::Drm {
                            self.error =
                                Some("Трек защищён DRM — воспроизведение недоступно".into());
                            self.stream = Some(info);
                            return;
                        }
                        let id = self.current.as_ref().map(|t| t.track.id).unwrap_or(0);
                        self.audio.play(id, &info, 0);
                        self.stream = Some(info);
                        if self.logged_in && id != 0 {
                            self.refresh_like_state(ctx, id);
                        }
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            Msg::Detail(res) => {
                if let Some(d) = self.detail.as_mut() {
                    d.loading = false;
                    match res {
                        Ok(page) => {
                            d.tracks = page.items;
                            d.next = page.next;
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
            }
            Msg::DetailMore(res) => {
                if let Some(d) = self.detail.as_mut() {
                    d.loading = false;
                    match res {
                        Ok(page) => {
                            d.tracks.extend(page.items);
                            d.next = page.next;
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
            }
            Msg::Cover { url, bytes } => {
                self.covers_pending.retain(|u| u != &url);
                if let Ok(bytes) = bytes {
                    if let Some(tex) = decode_texture(ctx, &url, &bytes) {
                        self.covers.insert(url, tex);
                    }
                }
            }
            Msg::LoginResult(res) => {
                self.login_waiting = false;
                match res {
                    Ok(token) => {
                        self.token = token;
                        self.client.set_token(Some(self.token.clone()));
                        self.logged_in = true;
                        self.login_status = Some(if self.remember_session {
                            "Вход выполнен (сессия сохранена)".into()
                        } else {
                            "Вход выполнен".into()
                        });
                        self.save_settings();
                        self.fetch_profile(ctx);
                        self.fetch_history(ctx);
                    }
                    Err(e) => self.login_status = Some(format!("Ошибка входа: {e}")),
                }
            }
            Msg::Profile(res) => match res {
                Ok(u) => self.me = Some(u),
                Err(e) => self.login_status = Some(format!("Профиль: {e}")),
            },
            Msg::History(res) => {
                self.history_loading = false;
                match res {
                    Ok(tracks) => self.history = tracks,
                    Err(e) => self.login_status = Some(format!("История: {e}")),
                }
            }
            Msg::Download(res) => {
                self.downloading = false;
                self.download_status = Some(match res {
                    Ok(path) => format!("Сохранено: {path}"),
                    Err(e) => format!("Ошибка скачивания: {e}"),
                });
            }
            Msg::Action { what, res } => {
                self.action_status = Some(match res {
                    Ok(()) => format!("{what}: выполнено"),
                    Err(e) => format!("{what}: {e}"),
                });
            }
            Msg::LikeState { track_id, res } => {
                if let Ok((liked, reposted)) = res {
                    self.like_state.insert(track_id, (liked, reposted));
                }
            }
            Msg::Comments(res) => {
                self.comments_loading = false;
                match res {
                    Ok(v) => self.comments = v,
                    Err(e) => self.error = Some(e),
                }
            }
            Msg::CommentPosted(res) => match res {
                Ok(_) => {
                    if let Some(t) = self.comments_for.clone() {
                        self.load_comments(ctx, t.track.id);
                    }
                }
                Err(e) => self.error = Some(e),
            },
            Msg::Tray(action) => match action {
                "toggle" => {
                    self.audio.toggle_pause();
                }
                "next" => self.next_track(ctx),
                "prev" => self.prev_track(ctx),
                "quit" => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                _ => {}
            },
        }
    }

    /// Load comments for a track into the comment panel state.
    fn load_comments(&mut self, ctx: &egui::Context, track_id: u64) {
        self.comments_loading = true;
        let client = self.client.clone();
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            client,
            move |c| {
                c.track_comments(ResourceId::Id(track_id), false)
                    .map_err(|e| e.to_string())
            },
            Msg::Comments,
        );
    }

    /// Open the comment panel for a track and load its comments.
    fn open_comments(&mut self, ctx: &egui::Context, track: Track) {
        let id = track.track.id;
        self.comments_for = Some(track);
        self.comments.clear();
        self.comment_text.clear();
        self.load_comments(ctx, id);
    }

    /// Post the typed comment for the open panel, then refresh.
    fn post_comment_now(&mut self, ctx: &egui::Context) {
        let Some(t) = self.comments_for.as_ref() else {
            return;
        };
        let id = t.track.id;
        let text = self.comment_text.trim().to_string();
        if text.is_empty() {
            return;
        }
        let client = self.client.clone();
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            client,
            move |c| c.post_comment(ResourceId::Id(id), &text).map_err(|e| e.to_string()),
            Msg::CommentPosted,
        );
        self.comment_text.clear();
    }

    /// Fetch (liked, reposted) state of a track for the logged-in user.
    fn refresh_like_state(&self, ctx: &egui::Context, track_id: u64) {
        let client = self.client.clone();
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            client,
            move |c| {
                let rid = ResourceId::Id(track_id);
                let liked = c.liked_by_me(rid.clone()).map_err(|e| e.to_string())?;
                let reposted = c.reposted_by_me(rid).map_err(|e| e.to_string())?;
                Ok((liked, reposted))
            },
            move |res| Msg::LikeState { track_id, res },
        );
    }

    /// Like or repost the currently playing track in the background.
    fn current_track_action(&self, ctx: &egui::Context, repost: bool) {
        let Some(t) = self.current.as_ref() else {
            return;
        };
        let id = t.track.id;
        let client = self.client.clone();
        let what = if repost { "Репост" } else { "Лайк" };
        spawn_client(
            ctx.clone(),
            self.tx.clone(),
            client,
            move |c| {
                let rid = ResourceId::Id(id);
                let currently = if repost {
                    c.reposted_by_me(rid.clone()).unwrap_or(false)
                } else {
                    c.liked_by_me(rid.clone()).unwrap_or(false)
                };
                let r = match (repost, currently) {
                    (true, true) => c.unrepost_track(rid),
                    (true, false) => c.repost_track(rid),
                    (false, true) => c.unlike_track(rid),
                    (false, false) => c.like_track(rid),
                };
                r.map_err(|e| e.to_string())
            },
            move |res| Msg::Action { what, res },
        );
    }
}

/// Row title for a track: `Title — Artist`.
fn track_line(t: &Track) -> String {
    let artist = t
        .user
        .as_ref()
        .and_then(|u| u.username.clone().or(u.full_name.clone()))
        .unwrap_or_default();
    if artist.is_empty() {
        t.track.title.clone()
    } else {
        format!("{} — {}", t.track.title, artist)
    }
}

/// Cover URL at 500 px (SoundCloud artwork URLs default to a 100 px `-large`).
fn cover_url(u: &str) -> String {
    u.replace("-large.", "-t500x500.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_line_includes_artist() {
        let t = Track {
            track: sc_api::models::BaseTrack {
                title: "One More Time".into(),
                ..Default::default()
            },
            user: Some(sc_api::models::BasicUser {
                username: Some("Daft Punk".into()),
                ..Default::default()
            }),
        };
        assert_eq!(track_line(&t), "One More Time — Daft Punk");
    }

    #[test]
    fn track_line_without_artist_is_just_the_title() {
        let t = Track {
            track: sc_api::models::BaseTrack {
                title: "Untitled".into(),
                ..Default::default()
            },
            user: None,
        };
        assert_eq!(track_line(&t), "Untitled");
    }

    #[test]
    fn repeat_mode_cycles() {
        assert_eq!(RepeatMode::Off.next(), RepeatMode::All);
        assert_eq!(RepeatMode::All.next(), RepeatMode::One);
        assert_eq!(RepeatMode::One.next(), RepeatMode::Off);
        assert_eq!(RepeatMode::from_str("all"), RepeatMode::All);
        assert_eq!(RepeatMode::from_str("one"), RepeatMode::One);
        assert_eq!(RepeatMode::from_str("nonsense"), RepeatMode::Off);
        assert_eq!(RepeatMode::All.as_str(), "all");
    }

    #[test]
    fn cover_url_upgrades_large_to_500() {
        assert_eq!(
            cover_url("https://i1.sndcdn.com/artworks-abc-large.jpg"),
            "https://i1.sndcdn.com/artworks-abc-t500x500.jpg"
        );
    }
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim()
        .to_string()
}

fn decode_texture(ctx: &egui::Context, url: &str, bytes: &[u8]) -> Option<TextureHandle> {
    let img = image::load_from_memory(bytes).ok()?;
    let img = img.thumbnail(256, 256).to_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    let pixels = img.into_raw();
    let color = ColorImage::from_rgba_unmultiplied(size, &pixels);
    Some(ctx.load_texture(format!("cover:{url}"), color, TextureOptions::LINEAR))
}

// ---------- UI ----------

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        while let Ok(msg) = self.rx.try_recv() {
            self.handle_msg(&ctx, msg);
        }
        self.audio.poll();
        if let Some(err) = self.audio.take_error() {
            self.error = Some(err);
        }
        if let Some(size) = ui.input(|i| i.viewport().inner_rect.map(|r| r.size())) {
            let w = size.x as u32;
            let h = size.y as u32;
            if w > 0 && h > 0 && self.win_size != Some([w, h]) {
                self.win_size = Some([w, h]);
            }
        }
        if self.first_frame {
            self.first_frame = false;
            self.apply_theme(&ctx);
            if self.logged_in {
                self.fetch_profile(&ctx);
                self.fetch_history(&ctx);
            }
            if self.audio.volume() < 1.0 {
                let v = self.audio.volume();
                self.audio.set_volume(v);
            }
        }
        // auto-advance when the current source ended on its own
        if self.audio.current_track().is_some() && self.audio.finished() {
            self.audio.clear_if_finished();
            if let Some(next) = self.pick_next(true) {
                self.play_from_queue(&ctx, next);
            }
        }

        // keyboard shortcuts (only when no text field has focus)
        if !ctx.egui_wants_keyboard_input() {
            ctx.input(|i| {
                if i.key_pressed(egui::Key::Space) {
                    self.audio.toggle_pause();
                }
                if i.key_pressed(egui::Key::ArrowRight) {
                    let pos = self.audio.position() + Duration::from_secs(5);
                    self.audio.seek(pos);
                }
                if i.key_pressed(egui::Key::ArrowLeft) {
                    let pos = self.audio.position().saturating_sub(Duration::from_secs(5));
                    self.audio.seek(pos);
                }
            });
        }

        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading(RichText::new("SoundCloud").strong());
                ui.separator();
                if ui
                    .selectable_label(self.tab == Tab::Search, "Поиск")
                    .clicked()
                {
                    self.tab = Tab::Search;
                }
                if ui
                    .selectable_label(self.tab == Tab::Account, "Аккаунт")
                    .clicked()
                {
                    self.tab = Tab::Account;
                    if self.logged_in && self.me.is_none() {
                        self.fetch_profile(&ctx);
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .button(if self.theme_light { "🌙" } else { "☀" })
                        .clicked()
                    {
                        self.theme_light = !self.theme_light;
                        self.apply_theme(&ctx);
                        self.save_settings();
                    }
                    ui.label(
                        RichText::new(if self.logged_in {
                            "✓ вход выполнен"
                        } else {
                            "анонимный режим"
                        })
                        .weak(),
                    );
                });
            });
            ui.add_space(4.0);
        });

        egui::Panel::bottom("player").show(ui, |ui| self.player_bar(ui, &ctx));
        egui::Panel::left("side")
            .default_size(220.0)
            .show(ui, |ui| self.sidebar(ui, &ctx));
        egui::CentralPanel::default_margins().show(ui, |ui| {
            if self.comments_for.is_some() {
                self.comments_panel(ui, &ctx);
            }
            if self.tab == Tab::Search && self.detail.is_some() {
                self.detail_view(ui, &ctx);
            } else {
                match self.tab {
                    Tab::Search => self.search_view(ui, &ctx),
                    Tab::Account => self.account_view(ui, &ctx),
                }
            }
        });

        // repaint while background work or playback is active
        if self.searching
            || self.loading_stream
            || self.login_waiting
            || self.downloading
            || !self.covers_pending.is_empty()
            || self.audio.current_track().is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }
}

impl App {
    fn sidebar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.add_space(8.0);
        ui.label(RichText::new("Очередь").strong());
        ui.add_space(4.0);
        if self.queue.is_empty() {
            ui.label(RichText::new("Пусто — выбери трек").weak());
            return;
        }
        let mut play_idx: Option<usize> = None;
        let queue = self.queue.clone();
        let mut active_resp: Option<egui::Response> = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (idx, t) in queue.iter().enumerate() {
                let active = self.current.as_ref().map(|c| c.track.id) == Some(t.track.id);
                let text = format!("{}. {}", idx + 1, track_line(t));
                let resp = ui.selectable_label(active, text);
                if resp.clicked() {
                    play_idx = Some(idx);
                }
                if active {
                    active_resp = Some(resp.clone());
                }
            }
            // keep the playing row visible
            if let Some(r) = &active_resp {
                r.scroll_to_me(Some(egui::Align::Center));
            }
        });
        if let Some(idx) = play_idx {
            self.play_from_queue(ctx, idx);
        }
    }

    fn search_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.label("Поиск:");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("исполнитель, трек, плейлист…")
                    .desired_width(340.0),
            );
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                self.start_search(ctx);
            }
            if ui.button("Найти").clicked() {
                self.start_search(ctx);
            }
            if ui
                .button("🔥 Лента")
                .on_hover_text("Персональная лента треков")
                .clicked()
            {
                self.start_feed(ctx);
            }
            ui.separator();
            for (val, label) in [
                ("", "всё"),
                ("tracks", "треки"),
                ("users", "юзеры"),
                ("playlists", "плейлисты"),
            ] {
                if ui.selectable_label(self.kind == val, label).clicked() {
                    self.kind = val.to_string();
                    if !self.query.trim().is_empty() {
                        self.start_search(ctx);
                    }
                }
            }
        });
        ui.add_space(6.0);
        if let Some(e) = &self.error {
            ui.colored_label(Color32::from_rgb(255, 100, 100), format!("⚠ {e}"));
        }
        if self.searching && self.results.is_empty() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Ищем…");
            });
            return;
        }
        if self.results.is_empty() {
            ui.label(RichText::new("Введите запрос и нажмите Enter.").weak());
            return;
        }

        // Snapshot what we render so the closure can also request covers.
        let results = self.results.clone();
        let current_id = self.current.as_ref().map(|c| c.track.id);
        let mut to_play: Option<Track> = None;
        let mut to_user: Option<User> = None;
        let mut to_playlist: Option<sc_api::models::Playlist> = None;
        let mut to_comments: Option<Track> = None;
        let mut covers_to_request: Vec<String> = Vec::new();

        egui::ScrollArea::vertical()
            .max_height(ui.available_height() - 44.0)
            .show(ui, |ui| {
                for item in &results {
                    match item {
                        SearchItem::Track(t) => {
                            let current = current_id == Some(t.track.id);
                            let cover_key = t.track.artwork_url.as_deref().map(cover_url);
                            let tex = cover_key.as_ref().and_then(|k| self.covers.get(k));
                            let resp = ui.horizontal(|ui| {
                                if let Some(tex) = tex {
                                    ui.add(egui::Image::from_texture((
                                        tex.id(),
                                        Vec2::splat(40.0),
                                    )));
                                } else {
                                    if let Some(k) = &cover_key {
                                        if !self.covers_pending.contains(k) {
                                            covers_to_request.push(k.clone());
                                        }
                                    }
                                    ui.allocate_exact_size(Vec2::splat(40.0), egui::Sense::hover());
                                }
                                let artist = t
                                    .user
                                    .as_ref()
                                    .and_then(|u| u.username.clone().or(u.full_name.clone()))
                                    .unwrap_or_default();
                                let text = format!(
                                    "{}\n{}  ·  {}",
                                    t.track.title,
                                    artist,
                                    fmt_ms(t.track.duration)
                                );
                                ui.add(
                                    egui::Button::new(text)
                                        .fill(if current {
                                            ui.visuals().selection.bg_fill
                                        } else {
                                            Color32::TRANSPARENT
                                        })
                                        .min_size(Vec2::new(ui.available_width(), 44.0)),
                                )
                                .on_hover_text("Нажмите, чтобы играть")
                            });
                            if resp.inner.clicked() {
                                to_play = Some((*t).clone());
                            }
                            if ui.button("💬").on_hover_text("Комментарии").clicked() {
                                to_comments = Some((*t).clone());
                            }
                        }
                        SearchItem::User(u) => {
                            let resp = ui.horizontal(|ui| {
                                ui.label(RichText::new("👤").size(20.0));
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(u.basic.username.clone().unwrap_or_default())
                                            .strong(),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "{} · {} треков · {} подписчиков",
                                            u.basic.full_name.clone().unwrap_or_default(),
                                            u.track_count.unwrap_or(0),
                                            u.followers_count.unwrap_or(0)
                                        ))
                                        .weak(),
                                    );
                                });
                            });
                            if resp
                                .response
                                .interact(egui::Sense::click())
                                .on_hover_text("Открыть треки пользователя")
                                .clicked()
                            {
                                to_user = Some(u.clone());
                            }
                        }
                        SearchItem::Playlist(p) => {
                            let resp = ui.horizontal(|ui| {
                                ui.label(RichText::new("📃").size(20.0));
                                ui.vertical(|ui| {
                                    ui.label(RichText::new(p.title.clone()).strong());
                                    ui.label(
                                        RichText::new(format!(
                                            "{} · {} треков",
                                            p.user
                                                .as_ref()
                                                .and_then(|u| u.username.clone())
                                                .unwrap_or_default(),
                                            p.track_count.unwrap_or(0)
                                        ))
                                        .weak(),
                                    );
                                });
                            });
                            if resp
                                .response
                                .interact(egui::Sense::click())
                                .on_hover_text("Открыть плейлист")
                                .clicked()
                            {
                                to_playlist = Some(p.clone());
                            }
                        }
                    }
                }
            });

        for url in covers_to_request {
            self.request_cover(ctx, &url);
        }
        if self.next_page.is_some() {
            ui.add_space(4.0);
            if ui
                .button(if self.searching {
                    "Загрузка…"
                } else {
                    "Загрузить ещё"
                })
                .clicked()
            {
                self.load_more(ctx);
            }
        }
        if let Some(u) = to_user {
            self.open_user(ctx, &u);
            return;
        }
        if let Some(p) = to_playlist {
            self.open_playlist(ctx, &p);
            return;
        }
        if let Some(t) = to_play {
            let queue: Vec<Track> = self
                .results
                .iter()
                .filter_map(|it| match it {
                    SearchItem::Track(t) => Some(t.clone()),
                    _ => None,
                })
                .collect();
            let queue = if queue.is_empty() {
                vec![t.clone()]
            } else {
                queue
            };
            self.play_track(ctx, t, queue);
        }
        if let Some(t) = to_comments {
            self.open_comments(ctx, t);
        }
    }

    fn detail_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(d) = self.detail.clone() else {
            return;
        };
        ui.horizontal(|ui| {
            if ui.button("← Назад").clicked() {
                self.detail = None;
            }
            ui.heading(d.title.clone());
        });
        ui.label(RichText::new(d.subtitle.clone()).weak());
        ui.add_space(6.0);
        if let Some(e) = &self.error {
            ui.colored_label(Color32::from_rgb(255, 100, 100), format!("⚠ {e}"));
        }
        if d.tracks.is_empty() {
            if d.loading {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Загружаем треки…");
                });
            } else {
                ui.label(RichText::new("Треков нет").weak());
            }
            return;
        }

        let current_id = self.current.as_ref().map(|c| c.track.id);
        let mut clicked: Option<usize> = None;
        let mut to_comments: Option<Track> = None;
        let mut covers_to_request: Vec<String> = Vec::new();
        let tracks = d.tracks.clone();
        egui::ScrollArea::vertical()
            .max_height(ui.available_height() - 44.0)
            .show(ui, |ui| {
                for (idx, t) in tracks.iter().enumerate() {
                    let current = current_id == Some(t.track.id);
                    let cover_key = t.track.artwork_url.as_deref().map(cover_url);
                    let tex = cover_key.as_ref().and_then(|k| self.covers.get(k));
                    let resp = ui.horizontal(|ui| {
                        if let Some(tex) = tex {
                            ui.add(egui::Image::from_texture((tex.id(), Vec2::splat(40.0))));
                        } else {
                            if let Some(k) = &cover_key {
                                if !self.covers_pending.contains(k) {
                                    covers_to_request.push(k.clone());
                                }
                            }
                            ui.allocate_exact_size(Vec2::splat(40.0), egui::Sense::hover());
                        }
                        let artist = t
                            .user
                            .as_ref()
                            .and_then(|u| u.username.clone().or(u.full_name.clone()))
                            .unwrap_or_default();
                        let text = format!(
                            "{}. {}
{}  ·  {}",
                            idx + 1,
                            t.track.title,
                            artist,
                            fmt_ms(t.track.duration)
                        );
                        ui.add(
                            egui::Button::new(text)
                                .fill(if current {
                                    ui.visuals().selection.bg_fill
                                } else {
                                    Color32::TRANSPARENT
                                })
                                .min_size(Vec2::new(ui.available_width(), 44.0)),
                        )
                        .on_hover_text("Нажмите, чтобы играть")
                    });
                    if resp.inner.clicked() {
                        clicked = Some(idx);
                    }
                    if ui.button("💬").on_hover_text("Комментарии").clicked() {
                        to_comments = Some(t.clone());
                    }
                }
            });
        for url in covers_to_request {
            self.request_cover(ctx, &url);
        }
        if d.next.is_some() {
            ui.add_space(4.0);
            if ui
                .button(if d.loading { "Загрузка…" } else { "Загрузить ещё" })
                .clicked()
            {
                self.load_more_detail(ctx);
            }
        }
        if let Some(idx) = clicked {
            if let Some(t) = tracks.get(idx).cloned() {
                self.play_track(ctx, t, tracks.clone());
            }
        }
        if let Some(t) = to_comments {
            self.open_comments(ctx, t);
        }
    }

    fn account_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if !self.logged_in {
            ui.heading("Вход в аккаунт SoundCloud");
            ui.add_space(6.0);
            ui.label(
                "Браузер откроется на странице входа SoundCloud. После подтверждения \
                 доступ вернётся сюда — токен подхватится автоматически.",
            );
            ui.add_space(4.0);
            if ui
                .checkbox(&mut self.remember_session, "Запомнить сессию (сохранить токен на диск)")
                .changed()
            {
                self.save_settings();
            }
            ui.add_space(8.0);
            if ui.button("Войти через браузер").clicked() {
                self.start_login(ctx);
            }
            ui.add_space(12.0);
            ui.label("Или вставьте access-токен вручную:");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.token)
                        .hint_text("OAuth access token")
                        .desired_width(420.0),
                );
                if ui.button("Использовать токен").clicked() && !self.token.trim().is_empty()
                {
                    let tok = self.token.trim().to_string();
                    self.client.set_token(Some(tok.clone()));
                    self.token = tok;
                    self.logged_in = true;
                    self.login_status = Some("Токен принят".into());
                    self.save_settings();
                    self.fetch_profile(ctx);
                    self.fetch_history(ctx);
                }
            });
            if let Some(s) = &self.login_status {
                ui.add_space(6.0);
                ui.label(s);
            }
            return;
        }

        // logged in
        if let Some(me) = self.me.clone() {
            ui.heading(format!(
                "{} (@{})",
                me.basic.full_name.clone().unwrap_or_default(),
                me.basic.username.clone().unwrap_or_default()
            ));
            ui.label(format!("Подписчиков: {}", me.followers_count.unwrap_or(0)));
        } else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Загружаем профиль…");
            });
        }
        if ui.button("Выйти").clicked() {
            self.client.set_token(None);
            self.logged_in = false;
            self.me = None;
            self.history.clear();
            self.token.clear();
            self.login_status = Some("Вы вышли из аккаунта".into());
            self.save_settings();
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("История прослушивания").strong());
            if ui.button("Обновить").clicked() {
                self.fetch_history(ctx);
            }
            if self.history_loading {
                ui.spinner();
            }
        });
        let mut to_play: Option<Track> = None;
        let history = self.history.clone();
        egui::ScrollArea::vertical().show(ui, |ui| {
            for t in &history {
                if ui.button(format!("▶ {}", track_line(t))).clicked()
                {
                    to_play = Some(t.clone());
                }
            }
        });
        if let Some(t) = to_play {
            self.play_track(ctx, t.clone(), vec![t]);
        }
    }

    /// Comment panel shown above the main content when a track is open.
    fn comments_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(t) = self.comments_for.clone() else {
            return;
        };
        ui.horizontal(|ui| {
            ui.heading(RichText::new(format!("💬 {}", track_line(&t))).strong());
            ui.add_space(8.0);
            if ui.button("✕ Закрыть").clicked() {
                self.comments_for = None;
            }
        });
        if self.comments_loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Загружаем комментарии…");
            });
        }
        let mut to_delete: Option<u64> = None;
        egui::ScrollArea::vertical()
            .max_height(200.0)
            .show(ui, |ui| {
                for c in &self.comments {
                    let user = c
                        .get("user")
                        .and_then(|u| u.get("username"))
                        .and_then(|u| u.as_str())
                        .unwrap_or("?");
                    let body = c.get("body").and_then(|b| b.as_str()).unwrap_or("");
                    let cid = c.get("id").and_then(|i| i.as_u64());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("@{user}")).strong());
                        ui.label(body);
                        if let Some(cid) = cid {
                            if ui
                                .small_button("🗑")
                                .on_hover_text("Удалить комментарий")
                                .clicked()
                            {
                                to_delete = Some(cid);
                            }
                        }
                    });
                    ui.separator();
                }
                if !self.comments_loading && self.comments.is_empty() {
                    ui.label(RichText::new("Комментариев нет.").weak());
                }
            });
        if let Some(cid) = to_delete {
            let client = self.client.clone();
            spawn_client(
                ctx.clone(),
                self.tx.clone(),
                client,
                move |c| {
                    c.delete_comment(ResourceId::Id(cid)).map_err(|e| e.to_string())
                },
                move |res| Msg::CommentPosted(res.map(|_| cid)),
            );
        }
        ui.horizontal(|ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.comment_text)
                    .hint_text("Написать комментарий…")
                    .desired_width(420.0),
            );
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if enter || ui.button("Отправить").clicked() {
                self.post_comment_now(ctx);
            }
        });
        ui.add_space(4.0);
        ui.separator();
    }

    fn player_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.add_space(6.0);
        let (title, artist, cover) = match &self.current {
            Some(t) => (
                t.track.title.clone(),
                t.user
                    .as_ref()
                    .and_then(|u| u.username.clone().or(u.full_name.clone()))
                    .unwrap_or_default(),
                t.track.artwork_url.clone(),
            ),
            None => ("Ничего не играет".to_string(), String::new(), None),
        };
        let cover_key = cover.as_deref().map(cover_url);
        let tex = cover_key.as_ref().and_then(|k| self.covers.get(k)).cloned();
        if let Some(k) = &cover_key {
            if tex.is_none() {
                let k = k.clone();
                self.request_cover(ctx, &k);
            }
        }
        ui.horizontal(|ui| {
            if let Some(t) = &tex {
                ui.add(egui::Image::from_texture((t.id(), Vec2::splat(48.0))));
            } else {
                ui.allocate_exact_size(Vec2::splat(48.0), egui::Sense::hover());
            }
            ui.vertical(|ui| {
                ui.label(RichText::new(title).strong());
                if !artist.is_empty() {
                    ui.label(RichText::new(artist).weak());
                }
            });
            ui.add_space(12.0);
            if ui.button("⏮").clicked() {
                self.prev_track(ctx);
            }
            let playing = !self.audio.is_paused() && self.audio.current_track().is_some();
            if ui.button(if playing { "⏸" } else { "▶" }).clicked() {
                self.audio.toggle_pause();
            }
            if ui.button("⏭").clicked() {
                self.next_track(ctx);
            }
            if ui
                .selectable_label(self.shuffle, "🔀")
                .on_hover_text("Перемешивать очередь")
                .clicked()
            {
                self.shuffle = !self.shuffle;
                self.save_settings();
            }
            let repeat_hint = match self.repeat {
                RepeatMode::Off => "Повтор выключен",
                RepeatMode::All => "Повтор очереди",
                RepeatMode::One => "Повтор трека",
            };
            if ui
                .button(self.repeat.label())
                .on_hover_text(repeat_hint)
                .clicked()
            {
                self.repeat = self.repeat.next();
                self.save_settings();
            }
            if ui.button("⏹").clicked() {
                self.audio.stop();
                self.stream = None;
                self.current = None;
            }
            ui.add_space(8.0);
            // progress
            let dur = self
                .audio
                .duration()
                .or_else(|| {
                    self.current
                        .as_ref()
                        .map(|t| Duration::from_millis(t.track.duration.max(0) as u64))
                })
                .unwrap_or_default();
            let pos = self.audio.position();
            let seekable = self.audio.seekable() && self.audio.current_track().is_some();
            let mut pos_secs = pos.as_secs_f32();
            let dur_secs = dur.as_secs_f32().max(1.0);
            ui.add_enabled(
                seekable,
                egui::Slider::new(&mut pos_secs, 0.0..=dur_secs).show_value(false),
            );
            if seekable && (pos_secs - pos.as_secs_f32()).abs() > 0.5 {
                self.audio.seek(Duration::from_secs_f32(pos_secs));
            }
            ui.label(format!(
                "{} / {}",
                fmt_secs(pos.as_secs()),
                fmt_secs(dur.as_secs())
            ));
            ui.add_space(8.0);
            let mut vol = self.audio.volume();
            ui.label("🔊");
            if ui
                .add(egui::Slider::new(&mut vol, 0.0..=1.5).show_value(false))
                .changed()
            {
                self.audio.set_volume(vol);
                self.save_settings();
            }
            let state = self
                .current
                .as_ref()
                .and_then(|t| self.like_state.get(&t.track.id).copied());
            let (liked, reposted) = state.unwrap_or((false, false));
            let like_hint = if liked {
                "Убрать лайк"
            } else {
                "Лайкнуть трек (нужен вход)"
            };
            let repost_hint = if reposted {
                "Убрать репост"
            } else {
                "Репостнуть трек (нужен вход)"
            };
            if ui
                .add_enabled(self.current.is_some(), egui::Button::new(if liked { "❤" } else { "♡" }))
                .on_hover_text(like_hint)
                .clicked()
            {
                self.current_track_action(ctx, false);
            }
            if ui
                .add_enabled(self.current.is_some(), egui::Button::new(if reposted { "🔁" } else { "⇄" }))
                .on_hover_text(repost_hint)
                .clicked()
            {
                self.current_track_action(ctx, true);
            }
            if ui
                .add_enabled(self.stream.is_some(), egui::Button::new("⬇"))
                .on_hover_text("Скачать текущий трек")
                .clicked()
            {
                self.download_current(ctx);
            }
        });
        if self.loading_stream {
            ui.label("Загружаем поток…");
        }
        if let Some(s) = &self.action_status {
            ui.label(RichText::new(s).weak());
        }
        if let Some(s) = &self.download_status {
            ui.label(RichText::new(s).weak());
        }
        ui.add_space(4.0);
    }
}

fn fmt_ms(ms: i64) -> String {
    fmt_secs((ms / 1000).max(0) as u64)
}

fn fmt_secs(s: u64) -> String {
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn main() -> eframe::Result {
    let (w, h, icon) = tray::app_icon_rgba();
    let saved = settings::Settings::load();
    let initial = match saved.window {
        Some([vw, vh]) if vw >= 400 && vh >= 300 => [vw as f32, vh as f32],
        _ => [1180.0, 760.0],
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(initial)
            .with_min_inner_size([860.0, 560.0])
            .with_title("Mecode SoundCloud")
            .with_icon(egui::IconData {
                width: w,
                height: h,
                rgba: icon,
            }),
        ..Default::default()
    };
    eframe::run_native(
        "Mecode SoundCloud",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}
