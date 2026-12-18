//! Stream resolution: picks the best playable source for a track.
//!
//! SoundCloud exposes each track's audio through *transcodings*:
//! - `progressive` – a plain media file (mp3), decodable directly;
//! - `hls` – an unencrypted HLS playlist (playable via ffmpeg);
//! - `cbc-encrypted-hls` / `ctr-encrypted-hls` – DRM-protected, unplayable.
//!
//! [`StreamInfo`] describes which one was chosen, without touching the
//! network for the final CDN URL until [`SoundCloudClient::resolve_stream`].

use crate::models::{BaseTrack, Transcoding};
use crate::{Error, Result};
use std::cmp::Reverse;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    /// Direct file (`.../stream/progressive`) — decode with rodio.
    Progressive,
    /// HLS playlist (`.../stream/hls`) — decode through ffmpeg.
    Hls,
    /// Only encrypted transcodings exist (DRM).
    Drm,
}

#[derive(Debug, Clone)]
pub struct StreamInfo {
    pub kind: StreamKind,
    /// Signed CDN URL (mp3 file or `playlist.m3u8`), empty for `Drm`.
    pub url: String,
    /// Human readable quality label, e.g. `aac_160k` / `mp3_1_0`.
    pub preset: String,
    /// `sq` (best) or `lq`; `None` for DRM-only.
    pub quality: Option<String>,
}

/// Ranking key (lower is better): full-length unencrypted first, and within
/// the same tier — progressive before HLS, then best quality (`sq`, bitrate).
/// Previews (`snipped`) are ranked last: SoundCloud serves 30-second snips to
/// some clients, and playing those instead of the full track is a bug.
fn rank(t: &Transcoding) -> (u8, u8, u8, Reverse<u32>) {
    let protocol = t.format.protocol.as_str();
    // Tier: 0 = full progressive, 1 = full plain HLS, 2 = DRM, 3 = snipped.
    let tier = if t.snipped {
        3
    } else if protocol == "progressive" {
        0
    } else if protocol.contains("encrypted") {
        2
    } else {
        1
    };
    let q = if t.quality == "sq" { 0 } else { 1 };
    // `abr_sq` is the adaptive preset: its URL is not a fixed-quality stream
    // and often 404s when resolved directly, so it ranks below concrete ones.
    let concrete = if t.preset.starts_with("abr") { 1 } else { 0 };
    (tier, q, concrete, Reverse(bitrate(&t.preset)))
}

/// Bitrate parsed from presets like `aac_160k` / `mp3_1_0`:
/// returns `160` for `aac_160k`; for non-`k` presets (mp3_1_0) falls back
/// to the trailing numeric part so ordering stays stable.
fn bitrate(preset: &str) -> u32 {
    let last = preset.rsplit('_').next().unwrap_or("");
    match last.strip_suffix('k').and_then(|s| s.parse().ok()) {
        Some(b) => b,
        None => preset
            .rsplit('_')
            .take(2)
            .collect::<Vec<_>>()
            .join("")
            .replace('_', "")
            .parse()
            .unwrap_or(0),
    }
}

/// Pick the best transcoding of a track: progressive > plain HLS > DRM.
pub fn best_transcoding(track: &BaseTrack) -> Option<&Transcoding> {
    let media = track.media.as_ref()?;
    media.transcodings.iter().min_by_key(|t| rank(t))
}

/// Classify a track's stream without any network access.
pub fn classify(track: &BaseTrack) -> StreamKind {
    match best_transcoding(track) {
        None => StreamKind::Drm,
        Some(t) => {
            let p = t.format.protocol.as_str();
            if p == "progressive" {
                StreamKind::Progressive
            } else if p.contains("encrypted") {
                StreamKind::Drm
            } else {
                StreamKind::Hls
            }
        }
    }
}

/// Resolve the chosen transcoding to a final signed CDN URL.
pub fn needs_drm(track: &BaseTrack) -> Result<()> {
    if classify(track) == StreamKind::Drm {
        Err(Error::DrmProtected)
    } else {
        Ok(())
    }
}
