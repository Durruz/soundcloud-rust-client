use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, USER_AGENT};

use crate::models::*;
use crate::Result;

const BASE: &str = "https://soundcloud.com";
const API: &str = "https://api-v2.soundcloud.com";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:93.0) Gecko/20100101 Firefox/93.0";
/// Last known-good public client_id; used only if page scraping fails.
const FALLBACK_CLIENT_ID: &str = "7TU25ksePHAUljYcNwlDpH2HcSuW6ILQ";

const ASSET_RE: &str = r#"src="(https://a-v2\.sndcdn\.com/assets/[^"]+\.js)""#;
const CID_RE: &str = r#"client_id\?:"([A-Za-z0-9]{16,64})""#;

#[derive(Clone)]
pub struct SoundCloudClient {
    http: reqwest::blocking::Client,
    client_id: String,
    /// OAuth token, mutable through `&self` so the client can be shared
    /// across UI/worker threads.
    token: Arc<Mutex<Option<String>>>,
    /// Track cache keyed by numeric id — avoids re-fetching on every click.
    tracks: Arc<Mutex<HashMap<u64, Track>>>,
    /// Short-lived response cache for anonymous GETs (rate-limit relief).
    cache: Arc<Mutex<HashMap<String, (serde_json::Value, std::time::Instant)>>>,
}

impl Default for SoundCloudClient {
    fn default() -> Self {
        Self::new(None)
    }
}

impl SoundCloudClient {
    pub fn new(client_id: Option<String>) -> Self {
        Self {
            http: reqwest::blocking::Client::builder()
                .user_agent(UA)
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("http client"),
            client_id: client_id.unwrap_or_default(),
            token: Arc::new(Mutex::new(None)),
            tracks: Arc::new(Mutex::new(HashMap::new())),
            cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// OAuth token (with or without the `OAuth ` prefix). Only needed for
    /// private endpoints: `me`, history, downloads of protected tracks.
    pub fn set_token(&self, token: Option<String>) {
        let clean = token
            .map(|t| t.trim().trim_start_matches("OAuth").trim().to_string())
            .filter(|t| !t.is_empty());
        if let Ok(mut g) = self.token.lock() {
            *g = clean;
        }
    }

    pub fn is_authenticated(&self) -> bool {
        self.token.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    /// Public web client_id, scraped once per process from soundcloud.com.
    pub fn resolve_client_id() -> Result<String> {
        static CACHE: OnceLock<String> = OnceLock::new();
        if let Some(s) = CACHE.get() {
            return Ok(s.to_string());
        }
        let found = scrape_client_id().unwrap_or_else(|_| FALLBACK_CLIENT_ID.to_string());
        Ok(CACHE.get_or_init(|| found).clone())
    }

    fn require_auth(&self) -> Result<()> {
        if self.is_authenticated() {
            Ok(())
        } else {
            Err(crate::Error::AuthRequired)
        }
    }

    fn headers(&self) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(USER_AGENT, HeaderValue::from_static(UA));
        h.insert(ACCEPT, HeaderValue::from_static("application/json"));
        let token = self.token.lock().ok().and_then(|g| g.clone());
        if let Some(t) = token {
            if let Ok(v) = HeaderValue::from_str(&format!("OAuth {t}")) {
                h.insert(AUTHORIZATION, v);
            }
        }
        h
    }

    fn cid(&self) -> Result<String> {
        if self.client_id.is_empty() {
            Self::resolve_client_id()
        } else {
            Ok(self.client_id.clone())
        }
    }

    /// Cache lifetime for anonymous GET responses.
    const CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(300);
    /// Hard cap on cached entries; oldest are evicted lazily.
    const CACHE_MAX: usize = 500;

    fn cache_get(&self, key: &str) -> Option<serde_json::Value> {
        let g = self.cache.lock().ok()?;
        let (v, t) = g.get(key)?;
        if t.elapsed() < Self::CACHE_TTL {
            Some(v.clone())
        } else {
            None
        }
    }

    fn cache_set(&self, key: &str, v: &serde_json::Value) {
        if let Ok(mut g) = self.cache.lock() {
            if g.len() >= Self::CACHE_MAX {
                let expired: Vec<String> = g
                    .iter()
                    .filter(|(_, (_, t))| t.elapsed() >= Self::CACHE_TTL)
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in expired {
                    g.remove(&k);
                }
                if g.len() >= Self::CACHE_MAX {
                    return;
                }
            }
            g.insert(key.to_string(), (v.clone(), std::time::Instant::now()));
        }
    }

    /// Drop all cached GET responses (call after login/logout state changes).
    pub fn clear_cache(&self) {
        if let Ok(mut g) = self.cache.lock() {
            g.clear();
        }
    }

    /// Raw GET against the internal API. Anonymous results are cached for
    /// [`Self::CACHE_TTL`]; `429`/`503` responses are retried with backoff
    /// (honouring `Retry-After` when present).
    pub fn get(&self, path: &str, params: &[(&str, String)]) -> Result<serde_json::Value> {
        let cid = self.cid()?;
        let mut p: Vec<(String, String)> = params
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        p.push(("client_id".to_string(), cid));
        let url = format!("{API}{path}");
        let anonymous = !self.is_authenticated();
        let cache_key = format!(
            "{url}?{}",
            p.iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&")
        );
        if anonymous {
            if let Some(v) = self.cache_get(&cache_key) {
                return Ok(v);
            }
        }
        let send = |http: &reqwest::blocking::Client| -> reqwest::Result<reqwest::blocking::Response> {
            http.get(&url).headers(self.headers()).query(&p).send()
        };
        let mut resp = send(&self.http)?;
        for attempt in 0..3u32 {
            let code = resp.status().as_u16();
            if code != 429 && code != 503 {
                break;
            }
            let wait = resp
                .headers()
                .get("Retry-After")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(1 + attempt as u64 * 2)
                .min(15);
            drop(resp);
            std::thread::sleep(std::time::Duration::from_secs(wait));
            resp = send(&self.http)?;
        }
        let status = resp.status();
        let body = resp.text()?;
        if !status.is_success() {
            return Err(crate::Error::Http {
                status: status.as_u16(),
                url,
                body: body.chars().take(300).collect(),
            });
        }
        let json: serde_json::Value = serde_json::from_str(&body)?;
        if anonymous {
            self.cache_set(&cache_key, &json);
        }
        Ok(json)
    }

    /// Authenticated non-GET request (likes, reposts, follows, …).
    fn write(&self, method: reqwest::Method, path: &str) -> Result<()> {
        self.require_auth()?;
        let cid = self.cid()?;
        let url = format!("{API}{path}");
        let mut resp = self
            .http
            .request(method.clone(), &url)
            .headers(self.headers())
            .query(&[("client_id", cid.clone())])
            .send()?;
        for attempt in 0..3u32 {
            let code = resp.status().as_u16();
            if code != 429 && code != 503 {
                break;
            }
            let wait = resp
                .headers()
                .get("Retry-After")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(1 + attempt as u64 * 2)
                .min(15);
            drop(resp);
            std::thread::sleep(std::time::Duration::from_secs(wait));
            resp = self
                .http
                .request(method.clone(), &url)
                .headers(self.headers())
                .query(&[("client_id", cid.clone())])
                .send()?;
        }
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().unwrap_or_default();
            return Err(crate::Error::Http {
                status,
                url,
                body: body.chars().take(300).collect(),
            });
        }
        Ok(())
    }

    pub fn like_track(&self, id: ResourceId) -> Result<()> {
        let t = self.track_id_of(id)?;
        self.write(reqwest::Method::POST, &format!("/tracks/{t}/liking"))
    }

    pub fn unlike_track(&self, id: ResourceId) -> Result<()> {
        let t = self.track_id_of(id)?;
        self.write(reqwest::Method::DELETE, &format!("/tracks/{t}/liking"))
    }

    pub fn repost_track(&self, id: ResourceId) -> Result<()> {
        let t = self.track_id_of(id)?;
        self.write(reqwest::Method::POST, &format!("/tracks/{t}/reposting"))
    }

    pub fn unrepost_track(&self, id: ResourceId) -> Result<()> {
        let t = self.track_id_of(id)?;
        self.write(reqwest::Method::DELETE, &format!("/tracks/{t}/reposting"))
    }

    /// Whether the authenticated user is among the recent likers of a track.
    /// The likers list is ordered newest-first, so recent likes are covered.
    pub fn liked_by_me(&self, track: ResourceId) -> Result<bool> {
        self.require_auth()?;
        let me_id = self.me()?.basic.id;
        let likers = self.track_likers(track)?;
        Ok(match me_id {
            Some(id) => likers.iter().any(|u| u.basic.id == Some(id)),
            None => false,
        })
    }

    /// Whether the authenticated user reposted the track (see [`Self::liked_by_me`]).
    pub fn reposted_by_me(&self, track: ResourceId) -> Result<bool> {
        self.require_auth()?;
        let me_id = self.me()?.basic.id;
        let reposters = self.track_reposters(track)?;
        Ok(match me_id {
            Some(id) => reposters.iter().any(|u| u.basic.id == Some(id)),
            None => false,
        })
    }

    /// Post a comment on a track; returns the new comment id (0 if unknown).
    pub fn post_comment(&self, track: ResourceId, text: &str) -> Result<u64> {
        self.require_auth()?;
        let t = self.track_id_of(track)?;
        let cid = self.cid()?;
        let url = format!("{API}/tracks/{t}/comments");
        let body = serde_json::to_string(&serde_json::json!({ "comment": text }))?;
        let resp = self
            .http
            .post(&url)
            .headers(self.headers())
            .query(&[("client_id", cid)])
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().unwrap_or_default();
            return Err(crate::Error::Http {
                status,
                url,
                body: body.chars().take(300).collect(),
            });
        }
        let text = resp.text()?;
        let v: serde_json::Value = serde_json::from_str(&text)?;
        Ok(v.get("id").and_then(|i| i.as_u64()).unwrap_or(0))
    }

    pub fn delete_comment(&self, id: ResourceId) -> Result<()> {
        self.write(reqwest::Method::DELETE, &format!("/comments/{id}"))
    }

    pub fn follow_user(&self, id: ResourceId) -> Result<()> {
        let u = self.user_id_of(id)?;
        self.write(reqwest::Method::POST, &format!("/users/{u}/following"))
    }

    pub fn unfollow_user(&self, id: ResourceId) -> Result<()> {
        let u = self.user_id_of(id)?;
        self.write(reqwest::Method::DELETE, &format!("/users/{u}/following"))
    }

    fn get_t<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<T> {
        Ok(serde_json::from_value(self.get(path, params)?)?)
    }

    /// Collection endpoints return `{"collection": [...]}`; a few
    /// (e.g. `/tracks?ids=`) return a bare array — both are accepted.
    fn coll<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<Vec<T>> {
        let v = self.get(path, params)?;
        let arr = if v.is_array() {
            v
        } else {
            v.get("collection")
                .cloned()
                .ok_or(crate::Error::Unresolvable)?
        };
        Ok(serde_json::from_value(arr)?)
    }

    fn page<'a>(
        &self,
        mut params: Vec<(&'a str, String)>,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Vec<(&'a str, String)> {
        params.push(("limit", limit.unwrap_or(25).to_string()));
        params.push(("offset", offset.unwrap_or(0).to_string()));
        params
    }

    // ==================== Resolve ====================

    fn resolve_url(&self, id: &ResourceId) -> String {
        match id {
            ResourceId::Url(u) => u.clone(),
            ResourceId::Path(p) => format!("{BASE}/{p}"),
            ResourceId::Id(i) => format!("{API}/tracks/{i}"),
        }
    }

    /// `/resolve?url=...` — anything: track, user or playlist.
    /// Branching is done on the `kind` field; an untagged enum would let
    /// the all-default `Track` variant swallow every response.
    pub fn resolve(&self, id: ResourceId) -> Result<Resource> {
        let v = self.get("/resolve", &[("url", self.resolve_url(&id))])?;
        let v = v.get("resource").cloned().unwrap_or(v);
        let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("");
        match kind {
            "track" => Ok(Resource::Track(serde_json::from_value(v)?)),
            "user" => Ok(Resource::User(serde_json::from_value(v)?)),
            "playlist" | "album" => Ok(Resource::Playlist(serde_json::from_value(v)?)),
            _ => Err(crate::Error::Unresolvable),
        }
    }

    // ==================== Tracks ====================

    pub fn get_track(&self, id: ResourceId) -> Result<Track> {
        match id {
            ResourceId::Id(i) => {
                if let Some(t) = self.tracks.lock().ok().and_then(|c| c.get(&i).cloned()) {
                    return Ok(t);
                }
                let t: Track = self.get_t(&format!("/tracks/{i}"), &[])?;
                self.remember(&t);
                Ok(t)
            }
            other => match self.resolve(other)? {
                Resource::Track(t) => {
                    self.remember(&t);
                    Ok(t)
                }
                _ => Err(crate::Error::Unresolvable),
            },
        }
    }

    /// Store a track in the in-memory cache (e.g. one coming from search results).
    pub fn remember(&self, t: &Track) {
        if t.track.id != 0 {
            if let Ok(mut c) = self.tracks.lock() {
                c.insert(t.track.id, t.clone());
            }
        }
    }

    /// Drop the cached copy so the next `get_track` refetches it.
    pub fn forget_track(&self, id: u64) {
        if let Ok(mut c) = self.tracks.lock() {
            c.remove(&id);
        }
    }

    /// Up to 50 ids at once.
    pub fn get_tracks(
        &self,
        ids: &[u64],
        playlist_id: Option<u64>,
        secret_token: Option<&str>,
    ) -> Result<Vec<Track>> {
        let mut p = vec![(
            "ids",
            ids.iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(","),
        )];
        if let Some(pl) = playlist_id {
            p.push(("playlistId", pl.to_string()));
        }
        if let Some(st) = secret_token {
            p.push(("playlistSecretToken", st.to_string()));
        }
        self.coll("/tracks", &p)
    }

    pub fn track_comments(&self, id: ResourceId, threaded: bool) -> Result<Vec<serde_json::Value>> {
        let t = self.track_id_of(id)?;
        let p = self.page(
            vec![("threaded", u32::from(threaded).to_string())],
            Some(25),
            None,
        );
        self.coll(&format!("/tracks/{t}/comments"), &p)
    }

    pub fn track_likers(&self, id: ResourceId) -> Result<Vec<User>> {
        let t = self.track_id_of(id)?;
        self.coll(&format!("/tracks/{t}/likers"), &[("limit", "25".into())])
    }

    pub fn track_reposters(&self, id: ResourceId) -> Result<Vec<User>> {
        let t = self.track_id_of(id)?;
        self.coll(&format!("/tracks/{t}/reposters"), &[("limit", "25".into())])
    }

    pub fn related_tracks(&self, id: ResourceId) -> Result<Vec<Track>> {
        let t = self.track_id_of(id)?;
        self.coll(&format!("/tracks/{t}/related"), &[])
    }

    pub fn track_playlists(&self, id: ResourceId) -> Result<Vec<Playlist>> {
        let t = self.track_id_of(id)?;
        self.coll(&format!("/tracks/{t}/playlists_without_albums"), &[])
    }

    pub fn track_albums(&self, id: ResourceId) -> Result<Vec<Playlist>> {
        let t = self.track_id_of(id)?;
        self.coll(&format!("/tracks/{t}/albums"), &[])
    }

    /// Playable stream URL of the best available quality.
    ///
    /// The transcoding `url` from the track JSON is an internal media
    /// endpoint (`.../stream/hls`): it must be requested with the
    /// `client_id` query parameter, which returns JSON `{"url": ...}`
    /// holding the real short-lived signed `playlist.m3u8`.
    pub fn stream_url(&self, id: ResourceId) -> Result<String> {
        let t = self.get_track(id)?;
        self.stream_url_for_track(&t)
    }

    /// Tracked stream URL without re-resolving a track we already have.
    ///
    /// Transcodings are tried best-first; CTR-encrypted
    /// (DRM-protected) variants are skipped in favor of plain ones.
    pub fn stream_url_for_track(&self, track: &Track) -> Result<String> {
        let mut last = crate::Error::NoStream;
        for url in ranked_transcoding_urls(&track.track) {
            let endpoint = url_to_api(&url);
            if endpoint.contains("encrypted") {
                last = crate::Error::DrmProtected;
                continue;
            }
            match self.get(&endpoint, &[]) {
                Ok(v) => match v.get("url").and_then(|x| x.as_str()) {
                    Some(u) => return Ok(u.to_string()),
                    None => last = crate::Error::NoStream,
                },
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Resolved playable stream together with its kind (progressive/HLS/DRM).
    ///
    /// Unlike [`Self::stream_url_for_track`], this does not probe several
    /// transcodings: it classifies the track first, then resolves the single
    /// best plain transcoding to a signed CDN URL.
    pub fn stream_info_for_track(&self, track: &Track) -> Result<crate::stream::StreamInfo> {
        use crate::stream::{best_transcoding, classify, StreamInfo, StreamKind};
        let tc = match best_transcoding(&track.track) {
            Some(tc) => tc,
            None => return Err(crate::Error::NoStream),
        };
        let kind = classify(&track.track);
        if kind == StreamKind::Drm {
            return Ok(StreamInfo {
                kind,
                url: String::new(),
                preset: tc.preset.clone(),
                quality: None,
            });
        }
        let endpoint = url_to_api(&tc.url);
        let v = self.get(&endpoint, &[])?;
        let url = v
            .get("url")
            .and_then(|u| u.as_str())
            .ok_or(crate::Error::NoStream)?
            .to_string();
        Ok(StreamInfo {
            kind,
            url,
            preset: tc.preset.clone(),
            quality: Some(tc.quality.clone()),
        })
    }

    pub fn stream_info(&self, id: ResourceId) -> Result<crate::stream::StreamInfo> {
        let t = self.get_track(id)?;
        self.stream_info_for_track(&t)
    }

    /// Original download URL — only for tracks the artist made downloadable, requires token.
    pub fn track_download_url(&self, id: ResourceId, secret_token: Option<&str>) -> Result<String> {
        self.require_auth()?;
        let t = self.track_id_of(id)?;
        let mut p: Vec<(&str, String)> = vec![];
        if let Some(st) = secret_token {
            p.push(("secret_token", st.to_string()));
        }
        let v = self.get(&format!("/tracks/{t}/download"), &p)?;
        v.get("url")
            .and_then(|u| u.as_str())
            .map(|s| s.to_string())
            .ok_or(crate::Error::NoStream)
    }

    fn track_id_of(&self, id: ResourceId) -> Result<String> {
        match id {
            ResourceId::Id(i) => Ok(i.to_string()),
            other => self.get_track(other).map(|t| t.track.id.to_string()),
        }
    }

    // ==================== Users ====================

    pub fn get_user(&self, id: ResourceId) -> Result<User> {
        match id {
            ResourceId::Id(i) => Ok(self.get_t(&format!("/users/{i}"), &[])?),
            other => match self.resolve(other)? {
                Resource::User(u) => Ok(u),
                _ => Err(crate::Error::Unresolvable),
            },
        }
    }

    pub fn user_by_username(&self, username: &str) -> Result<User> {
        self.get_user(ResourceId::Url(format!("{BASE}/{username}")))
    }

    pub fn user_tracks(
        &self,
        id: ResourceId,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<Vec<Track>> {
        let u = self.user_id_of(id)?;
        self.coll(
            &format!("/users/{u}/tracks"),
            &self.page(vec![], limit, offset),
        )
    }

    pub fn user_playlists(
        &self,
        id: ResourceId,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<Vec<Playlist>> {
        let u = self.user_id_of(id)?;
        self.coll(
            &format!("/users/{u}/playlists"),
            &self.page(vec![], limit, offset),
        )
    }

    pub fn user_followers(
        &self,
        id: ResourceId,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<Vec<User>> {
        let u = self.user_id_of(id)?;
        self.coll(
            &format!("/users/{u}/followers"),
            &self.page(vec![], limit, offset),
        )
    }

    pub fn user_followings(
        &self,
        id: ResourceId,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<Vec<User>> {
        let u = self.user_id_of(id)?;
        self.coll(
            &format!("/users/{u}/followings"),
            &self.page(vec![], limit, offset),
        )
    }

    pub fn user_reposts(
        &self,
        id: ResourceId,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<Vec<serde_json::Value>> {
        let u = self.user_id_of(id)?;
        self.coll(
            &format!("/stream/users/{u}/reposts"),
            &self.page(vec![], limit, offset),
        )
    }

    fn user_id_of(&self, id: ResourceId) -> Result<String> {
        let u = self.get_user(id)?;
        u.basic
            .id
            .map(|i| i.to_string())
            .ok_or(crate::Error::Unresolvable)
    }

    // ==================== Playlists ====================

    pub fn get_playlist(&self, id: ResourceId) -> Result<Playlist> {
        match id {
            ResourceId::Id(i) => Ok(self.get_t(&format!("/playlists/{i}"), &[])?),
            other => match self.resolve(other)? {
                Resource::Playlist(p) => Ok(p),
                _ => Err(crate::Error::Unresolvable),
            },
        }
    }

    /// Tracks of a playlist with full details (batch endpoint, 50 ids per call).
    pub fn playlist_tracks(&self, id: ResourceId) -> Result<Vec<Track>> {
        let p = self.get_playlist(id)?;
        let ids: Vec<u64> = p
            .tracks
            .clone()
            .unwrap_or_default()
            .iter()
            .map(|t| t.track.id)
            .filter(|i| *i != 0)
            .collect();
        let mut out = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(50) {
            out.extend(self.get_tracks(chunk, Some(p.id), p.secret_token.as_deref())?);
        }
        Ok(out)
    }

    // ==================== Search ====================

    /// `kind`: None (everything) | "tracks" | "users" | "playlists" | "albums"
    pub fn search(
        &self,
        q: &str,
        kind: Option<&str>,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<Vec<SearchItem>> {
        let path = match kind {
            None => "/search",
            Some("tracks") => "/search/tracks",
            Some("users" | "artists") => "/search/users",
            Some("playlists") => "/search/playlists",
            Some("albums") => "/search/albums",
            _ => return Err(crate::Error::Unresolvable),
        };
        let p = self.page(vec![("q", q.to_string())], limit, offset);
        let items: Vec<SearchItem> = self.coll(path, &p)?;
        for it in &items {
            if let SearchItem::Track(t) = it {
                if t.track.media.is_some() {
                    self.remember(t);
                }
            }
        }
        Ok(items)
    }

    /// Search with the server's `next_href` cursor, so the UI can load more.
    pub fn search_page(
        &self,
        q: &str,
        kind: Option<&str>,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<Page<SearchItem>> {
        let path = match kind {
            None => "/search",
            Some("tracks") => "/search/tracks",
            Some("users" | "artists") => "/search/users",
            Some("playlists") => "/search/playlists",
            Some("albums") => "/search/albums",
            _ => return Err(crate::Error::Unresolvable),
        };
        let p = self.page(vec![("q", q.to_string())], limit, offset);
        let v = self.get(path, &p)?;
        let next = v
            .get("next_href")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        let items: Vec<SearchItem> = serde_json::from_value(
            v.get("collection")
                .cloned()
                .ok_or(crate::Error::Unresolvable)?,
        )?;
        for it in &items {
            if let SearchItem::Track(t) = it {
                if t.track.media.is_some() {
                    self.remember(t);
                }
            }
        }
        Ok(Page { items, next })
    }

    /// Personalized feed: the default track stream (empty-query search).
    pub fn feed_page(&self, limit: Option<usize>) -> Result<Page<SearchItem>> {
        self.search_page("", Some("tracks"), limit, None)
    }

    /// User's tracks with pagination.
    pub fn user_tracks_page(
        &self,
        id: ResourceId,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<Page<Track>> {
        let u = self.user_id_of(id)?;
        let v = self.get(
            &format!("/users/{u}/tracks"),
            &self.page(vec![], limit, offset),
        )?;
        let next = v
            .get("next_href")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        let items: Vec<Track> = serde_json::from_value(
            v.get("collection")
                .cloned()
                .ok_or(crate::Error::Unresolvable)?,
        )?;
        for t in &items {
            if t.track.media.is_some() {
                self.remember(t);
            }
        }
        Ok(Page { items, next })
    }

    /// Fetch the next page from a `next_href` returned by a previous page.
    pub fn next_page<T: serde::de::DeserializeOwned>(&self, next_href: &str) -> Result<Page<T>> {
        let path = url_to_api(next_href);
        let v = self.get(&path, &[])?;
        let next = v
            .get("next_href")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        let items: Vec<T> = serde_json::from_value(
            v.get("collection")
                .cloned()
                .ok_or(crate::Error::Unresolvable)?,
        )?;
        Ok(Page { items, next })
    }

    pub fn tag_tracks(
        &self,
        tag: &str,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<Vec<Track>> {
        let p = self.page(vec![], limit, offset);
        self.coll(&format!("/recent-tracks/{tag}"), &p)
    }

    // ==================== Auth (_me_) ====================

    pub fn me(&self) -> Result<User> {
        self.require_auth()?;
        self.get_t("/me", &[])
    }

    pub fn my_history(
        &self,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<Vec<serde_json::Value>> {
        self.require_auth()?;
        self.coll("/me/play-history/tracks", &self.page(vec![], limit, offset))
    }

    pub fn my_stream(
        &self,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<Vec<serde_json::Value>> {
        self.require_auth()?;
        self.coll("/stream", &self.page(vec![], limit, offset))
    }
}

/// Transcoding URLs best-first (sq > bitrate), used by stream resolvers.
fn ranked_transcoding_urls(track: &crate::models::BaseTrack) -> Vec<String> {
    track
        .media
        .as_ref()
        .map(|m| {
            let mut tcs: Vec<&crate::models::Transcoding> = m.transcodings.iter().collect();
            tcs.sort_by_key(|t| std::cmp::Reverse((t.quality == "sq", parse_bitrate(&t.preset))));
            tcs.into_iter().map(|t| t.url.clone()).collect()
        })
        .unwrap_or_default()
}

fn parse_bitrate(preset: &str) -> u32 {
    preset
        .strip_prefix("aac_")
        .and_then(|s| s.strip_suffix('k'))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// Converts a media endpoint URL into its API-relative path
/// (`https://api-v2.soundcloud.com/media/...` -> `/media/...`).
fn url_to_api(url: &str) -> String {
    if let Some(p) = url.find(API) {
        return url[p + API.len()..].to_string();
    }
    url.to_string()
}

fn scrape_client_id() -> Result<String> {
    let re_asset = regex::Regex::new(ASSET_RE).expect("asset regex");
    let re_cid = regex::Regex::new(CID_RE).expect("cid regex");
    let http = reqwest::blocking::Client::builder()
        .user_agent(UA)
        .build()?;
    let html = http.get(BASE).send()?.text()?;
    for url in re_asset.captures_iter(&html).map(|c| c[1].to_string()) {
        let js = http.get(&url).send()?.text()?;
        if let Some(m) = re_cid.captures(&js) {
            return Ok(m[1].to_string());
        }
    }
    Err(crate::Error::ClientId)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_cache_roundtrip() {
        let c = SoundCloudClient::new(Some("cid".into()));
        let key = "https://api.example/x?a=1";
        assert!(c.cache_get(key).is_none());
        c.cache_set(key, &serde_json::json!({"a": 1}));
        let v = c.cache_get(key).unwrap();
        assert_eq!(v, serde_json::json!({"a": 1}));
        c.clear_cache();
        assert!(c.cache_get(key).is_none());
    }
}
