use serde::{Deserialize, Serialize};

/// Resource by numeric ID, full URL or relative path (`user/title`).
#[derive(Debug, Clone, PartialEq)]
pub enum ResourceId {
    Id(u64),
    Url(String),
    Path(String),
}

impl From<&str> for ResourceId {
    fn from(s: &str) -> Self {
        let t = s.trim();
        if let Ok(id) = t.parse::<u64>() {
            ResourceId::Id(id)
        } else if t.starts_with("http") {
            ResourceId::Url(t.to_string())
        } else {
            ResourceId::Path(t.to_string())
        }
    }
}

impl std::fmt::Display for ResourceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResourceId::Id(id) => write!(f, "{id}"),
            ResourceId::Url(u) => write!(f, "{u}"),
            ResourceId::Path(p) => write!(f, "{p}"),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Media {
    #[serde(default)]
    pub transcodings: Vec<Transcoding>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Transcoding {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub preset: String,
    #[serde(default)]
    pub duration: i64,
    #[serde(default)]
    pub format: TranscodingFormat,
    #[serde(default)]
    pub quality: String,
    #[serde(default)]
    pub snipped: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TranscodingFormat {
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub mime_type: String,
}

fn parse_rate(preset: &str) -> u32 {
    preset
        .strip_prefix("aac_")
        .and_then(|s| s.strip_suffix('k'))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BaseTrack {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub tag_list: String,
    #[serde(default)]
    pub permalink: String,
    #[serde(default)]
    pub permalink_url: String,
    #[serde(default)]
    pub description: Option<String>,
    /// milliseconds
    #[serde(default)]
    pub duration: i64,
    /// full duration, ms (differs from `duration` for snipped previews)
    #[serde(default)]
    pub full_duration: i64,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub display_date: Option<String>,
    #[serde(default)]
    pub artwork_url: Option<String>,
    #[serde(default)]
    pub likes_count: Option<i64>,
    #[serde(default)]
    pub reposts_count: Option<i64>,
    #[serde(default)]
    pub comment_count: Option<i64>,
    #[serde(default)]
    pub playback_count: Option<i64>,
    #[serde(default)]
    pub download_count: Option<i64>,
    #[serde(default)]
    pub downloadable: bool,
    #[serde(default)]
    pub streamable: bool,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub commentable: bool,
    #[serde(default)]
    pub waveform_url: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub label_name: Option<String>,
    #[serde(default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub purchase_title: Option<String>,
    #[serde(default)]
    pub purchase_url: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub secret_token: Option<String>,
    #[serde(default)]
    pub media: Option<Media>,
    #[serde(default)]
    pub urn: Option<String>,
    #[serde(default)]
    pub user_urn: Option<String>,
    #[serde(default)]
    pub user_id: Option<u64>,
    #[serde(default)]
    pub station_urn: Option<String>,
}

impl BaseTrack {
    /// Best-quality stream URL (prefers sq, then highest bitrate).
    pub fn stream_url(&self) -> Option<String> {
        let tc = self
            .media
            .as_ref()?
            .transcodings
            .iter()
            .max_by_key(|t| (matches!(t.quality.as_str(), "sq"), parse_rate(&t.preset)))?;
        if tc.url.is_empty() {
            None
        } else {
            Some(tc.url.clone())
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Track {
    #[serde(default, flatten)]
    pub track: BaseTrack,
    #[serde(default)]
    pub user: Option<BasicUser>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BasicUser {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub full_name: Option<String>,
    #[serde(default)]
    pub first_name: Option<String>,
    #[serde(default)]
    pub last_name: Option<String>,
    #[serde(default)]
    pub permalink: Option<String>,
    #[serde(default)]
    pub permalink_url: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub verified: Option<bool>,
    #[serde(default)]
    pub station_urn: Option<String>,
    #[serde(default, alias = "urn")]
    pub urn: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct User {
    #[serde(default, flatten)]
    pub basic: BasicUser,
    #[serde(default)]
    pub city: Option<String>,
    #[serde(default)]
    pub country_code: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub followers_count: Option<i64>,
    #[serde(default)]
    pub track_count: Option<i64>,
    #[serde(default)]
    pub playlist_count: Option<i64>,
    #[serde(default)]
    pub groups_count: Option<i64>,
    #[serde(default)]
    pub likes_count: Option<i64>,
    #[serde(default)]
    pub reposts_count: Option<i64>,
    #[serde(default)]
    pub comment_count: Option<i64>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub public: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Playlist {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub is_album: bool,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub track_count: Option<i64>,
    #[serde(default)]
    pub duration: i64,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub artwork_url: Option<String>,
    #[serde(default)]
    pub permalink: Option<String>,
    #[serde(default)]
    pub permalink_url: Option<String>,
    #[serde(default)]
    pub likes_count: Option<i64>,
    #[serde(default)]
    pub reposts_count: Option<i64>,
    #[serde(default)]
    pub public: Option<bool>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub tag_list: String,
    #[serde(default)]
    pub secret_token: Option<String>,
    #[serde(default)]
    pub user: Option<BasicUser>,
    #[serde(default)]
    pub tracks: Option<Vec<Track>>,
}

/// Resolved resource from `/resolve` — variants by kind.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
#[allow(clippy::large_enum_variant)]
pub enum Resource {
    Track(Track),
    User(User),
    Playlist(Playlist),
    Other(serde_json::Value),
}

/// Search result item keyed by `kind`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
#[allow(clippy::large_enum_variant)]
pub enum SearchItem {
    Track(Track),
    User(User),
    Playlist(Playlist),
}

/// One page of a collection plus the server's cursor for the next one.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Page<T> {
    #[serde(default)]
    pub items: Vec<T>,
    /// Absolute `next_href` URL returned by SoundCloud, or `None` at the end.
    #[serde(default)]
    pub next: Option<String>,
}

impl<T> Page<T> {
    pub fn has_more(&self) -> bool {
        self.next.is_some()
    }

    pub fn map<U>(self, f: impl FnMut(T) -> U) -> Page<U> {
        Page {
            items: self.items.into_iter().map(f).collect(),
            next: self.next,
        }
    }
}
