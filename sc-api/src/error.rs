use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("HTTP {status} for {url}: {body}")]
    Http {
        status: u16,
        url: String,
        body: String,
    },
    #[error("client_id not found (SoundCloud changed the page?)")]
    ClientId,
    #[error("URL/ID does not resolve to a resource")]
    Unresolvable,
    #[error("resource has no stream URL (private, deleted or unstreamable)")]
    NoStream,
    #[error("track is protected (CTR-encrypted / DRM) and cannot be downloaded here")]
    DrmProtected,
    #[error("authentication required for this endpoint")]
    AuthRequired,
    #[error("request failed: {0}")]
    Reqwest(#[from] reqwest::Error),
    #[error("JSON parse failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn is_not_found(&self) -> bool {
        matches!(self, Error::Http { status, .. } if *status == 404)
    }
}
