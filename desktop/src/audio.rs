//! Audio playback engine.
//!
//! Two decoding paths, both feeding the same `rodio::Player`:
//! - **Progressive** mp3 (direct file) — downloaded into memory, decoded by rodio.
//! - **HLS** — segments are fetched with reqwest into a temp dir (see [`crate::hls`]),
//!   then `ffmpeg` decodes the local playlist into raw f32le PCM that is fed
//!   to rodio as a custom `Source`.
//!
//! One track at a time: position polling, pause/resume, seek (only for the
//! in-memory progressive sources), volume.

use std::io::Cursor;
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rodio::source::Source;
use rodio::{ChannelCount, Player, SampleRate};
use sc_api::stream::StreamInfo;
use sc_api::StreamKind;

use crate::hls::{self, LocalHls};

pub const PCM_RATE: u32 = 48_000;
pub const PCM_CHANNELS: u16 = 2;

/// Result of the background stream preparation: either raw mp3 bytes
/// (progressive) or a downloaded local HLS playlist.
pub type Prepared = Result<PreparedStream, String>;

pub enum PreparedStream {
    Progressive(Vec<u8>),
    Hls(LocalHls),
}

pub(crate) struct Shared {
    pub(crate) error: Mutex<Option<String>>,
    pub(crate) duration_ms: AtomicU64,
    pub(crate) token: AtomicU64,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            error: Mutex::new(None),
            duration_ms: AtomicU64::new(0),
            token: AtomicU64::new(0),
        }
    }
}

/// The UI thread calls [`AudioEngine::poll`] once per frame; it attaches the
/// decoded source as soon as the background preparation is ready.
pub struct AudioEngine {
    _sink: Option<rodio::MixerDeviceSink>,
    player: Option<Player>,
    shared: Arc<Shared>,
    ffmpeg: Option<Child>,
    track_id: Option<u64>,
    volume: f32,
    token: u64,
    /// Progressive sources are decoded from memory, so seeking works.
    seekable: bool,
    /// Pending stream preparation for the current token.
    pending: Option<Receiver<Prepared>>,
    pending_token: u64,
    loading: bool,
    /// A newly created `Player` is empty until decoding finishes. Distinguish
    /// that state from a source which has actually reached its end.
    has_source: bool,
    /// HLS streams are seeked by restarting ffmpeg at the requested position
    /// on the already-downloaded local playlist, so the engine keeps it for
    /// the lifetime of the track.
    local_hls: Option<LocalHls>,
    /// Offset added to the rodio player clock (non-zero after an HLS seek).
    base_offset: Duration,
}

impl AudioEngine {
    pub fn new() -> Self {
        let sink = rodio::DeviceSinkBuilder::open_default_sink().ok();
        Self {
            _sink: sink,
            player: None,
            shared: Arc::new(Shared::default()),
            ffmpeg: None,
            track_id: None,
            volume: 0.8,
            token: 0,
            seekable: false,
            pending: None,
            pending_token: 0,
            loading: false,
            has_source: false,
            local_hls: None,
            base_offset: Duration::ZERO,
        }
    }

    fn stop_current(&mut self) {
        self.token += 1;
        self.shared.token.store(self.token, Ordering::SeqCst);
        if let Some(rx) = self.pending.take() {
            // tell a cancelled HLS download to stop as soon as it can
            drop(rx);
        }
        self.loading = false;
        if let Some(mut child) = self.ffmpeg.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(p) = self.player.take() {
            p.stop();
        }
        if let Some(local) = self.local_hls.take() {
            hls::cleanup(&local);
        }
        self.track_id = None;
        self.seekable = false;
        self.has_source = false;
        self.base_offset = Duration::ZERO;
        self.shared.duration_ms.store(0, Ordering::SeqCst);
    }

    pub fn stop(&mut self) {
        self.stop_current();
    }

    /// Start playing a resolved stream. Returns immediately: downloading and
    /// decoding happen on background threads / on later [`Self::poll`] calls.
    pub fn play(&mut self, track_id: u64, info: &StreamInfo, _track_duration_ms: i64) {
        self.stop_current();
        let Some(sink) = self._sink.as_ref() else {
            *self.shared.error.lock().unwrap() =
                Some("Аудиоустройство не найдено (нет вывода звука)".into());
            return;
        };
        *self.shared.error.lock().unwrap() = None;
        let player = Player::connect_new(sink.mixer());
        player.set_volume(self.volume);
        self.player = Some(player);
        self.track_id = Some(track_id);
        let my_token = self.token;
        match info.kind {
            StreamKind::Progressive => {
                self.seekable = true;
                let url = info.url.clone();
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(http_get_bytes(&url).map(PreparedStream::Progressive));
                });
                self.pending = Some(rx);
                self.pending_token = my_token;
                self.loading = true;
            }
            StreamKind::Hls => {
                // Seeking an HLS stream restarts ffmpeg from the requested
                // position on the local playlist (see `seek`).
                self.seekable = true;
                let url = info.url.clone();
                let shared = self.shared.clone();
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let res = hls::download_all(&url, &shared, my_token).map(PreparedStream::Hls);
                    let _ = tx.send(res);
                });
                self.pending = Some(rx);
                self.pending_token = my_token;
                self.loading = true;
            }
            StreamKind::Drm => {
                *self.shared.error.lock().unwrap() =
                    Some("Трек защищён DRM и не может быть воспроизведён".into());
                self.stop_current();
            }
        }
    }

    /// Must be called every frame from the UI thread. Attaches decoded audio
    /// when the background preparation completes; cheap when nothing pending.
    pub fn poll(&mut self) {
        let Some(rx) = self.pending.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(PreparedStream::Progressive(bytes))) => {
                self.loading = false;
                if self.pending_token == self.token {
                    self.attach_mp3(bytes);
                }
            }
            Ok(Ok(PreparedStream::Hls(hls))) => {
                self.loading = false;
                if self.pending_token == self.token {
                    self.attach_hls(hls);
                } else {
                    hls::cleanup(&hls);
                }
            }
            Ok(Err(e)) => {
                self.loading = false;
                if self.pending_token == self.token {
                    if e != "__cancel__" {
                        *self.shared.error.lock().unwrap() = Some(e);
                    }
                    self.stop_current();
                }
            }
            Err(TryRecvError::Empty) => {
                if self.pending_token == self.token {
                    self.pending = Some(rx);
                }
            }
            Err(TryRecvError::Disconnected) => {
                self.loading = false;
                if self.pending_token == self.token {
                    *self.shared.error.lock().unwrap() = Some("загрузка потока прервана".into());
                    self.stop_current();
                }
            }
        }
    }

    fn attach_mp3(&mut self, bytes: Vec<u8>) {
        let len = bytes.len() as u64;
        let dec = rodio::Decoder::builder()
            .with_data(Cursor::new(bytes))
            .with_hint("mp3")
            .with_byte_len(len)
            .with_gapless(true)
            .build();
        match dec {
            Ok(d) => {
                if let Some(dur) = d.total_duration() {
                    self.shared
                        .duration_ms
                        .store(dur.as_millis() as u64, Ordering::SeqCst);
                }
                if let Some(p) = self.player.as_ref() {
                    p.append(d);
                    self.has_source = true;
                    p.play();
                }
            }
            Err(e) => {
                *self.shared.error.lock().unwrap() = Some(format!("декодирование: {e}"));
                self.stop_current();
            }
        }
    }

    fn attach_hls(&mut self, local: LocalHls) {
        self.local_hls = Some(local);
        self.start_hls_decode(Duration::ZERO);
    }

    /// Spawn ffmpeg on the downloaded local playlist starting at `from` and
    /// attach its PCM output to the current player.
    fn start_hls_decode(&mut self, from: Duration) {
        let Some(local) = self.local_hls.clone() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let my_token = self.token;
        match hls::spawn_pcm(&local, tx, self.shared.clone(), my_token, from) {
            Ok(child) => {
                let src = PcmSource::new(rx, my_token, self.shared.clone());
                if let Some(p) = self.player.as_ref() {
                    p.append(src);
                    self.has_source = true;
                    p.play();
                }
                self.ffmpeg = Some(child);
            }
            Err(e) => {
                *self.shared.error.lock().unwrap() = Some(e);
                self.stop_current();
            }
        }
    }

    pub fn toggle_pause(&mut self) -> bool {
        let Some(p) = self.player.as_ref() else {
            return false;
        };
        if p.is_paused() {
            p.play();
            false
        } else {
            p.pause();
            true
        }
    }

    pub fn is_paused(&self) -> bool {
        self.player.as_ref().map(|p| p.is_paused()).unwrap_or(true)
    }

    pub fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.5);
        if let Some(p) = self.player.as_ref() {
            p.set_volume(self.volume);
        }
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    pub fn seek(&mut self, pos: Duration) {
        if !self.seekable || self.track_id.is_none() || self.loading || self.pending.is_some() {
            return;
        }
        if self.local_hls.is_some() {
            self.seek_hls(pos);
            return;
        }
        if let Some(p) = self.player.as_ref() {
            let _ = p.try_seek(pos);
        }
    }

    /// HLS: stop the current ffmpeg/player and restart decoding at `pos`.
    fn seek_hls(&mut self, pos: Duration) {
        let Some(sink) = self._sink.as_ref() else {
            return;
        };
        // Tokens are monotonic: bumping it makes the old pump thread exit and
        // drops any buffered PCM from the previous position.
        self.token += 1;
        self.shared.token.store(self.token, Ordering::SeqCst);
        if let Some(mut child) = self.ffmpeg.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(p) = self.player.take() {
            p.stop();
        }
        let player = Player::connect_new(sink.mixer());
        player.set_volume(self.volume);
        self.player = Some(player);
        self.base_offset = pos;
        self.has_source = false;
        self.start_hls_decode(pos);
    }

    pub fn position(&self) -> Duration {
        let pos = self
            .player
            .as_ref()
            .map(|p| p.get_pos())
            .unwrap_or_default();
        self.base_offset + pos
    }

    pub fn duration(&self) -> Option<Duration> {
        let ms = self.shared.duration_ms.load(Ordering::SeqCst);
        if ms > 0 {
            Some(Duration::from_millis(ms))
        } else {
            None
        }
    }

    /// True only after an attached source finished on its own. An empty player
    /// is also the initial state while its stream is being downloaded/decoded.
    pub fn finished(&self) -> bool {
        !self.loading
            && self.pending.is_none()
            && self.has_source
            && self.player.as_ref().map(|p| p.empty()).unwrap_or(false)
    }

    pub fn take_error(&self) -> Option<String> {
        self.shared.error.lock().unwrap().clone()
    }

    pub fn clear_error(&self) {
        *self.shared.error.lock().unwrap() = None;
    }

    pub fn current_track(&self) -> Option<u64> {
        self.track_id
    }

    pub fn seekable(&self) -> bool {
        self.seekable
    }

    /// Drop the current source once it has finished naturally.
    pub fn clear_if_finished(&mut self) {
        if self.player.is_some() && self.finished() {
            self.stop_current();
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop_current();
    }
}

fn http_get_bytes(url: &str) -> Result<Vec<u8>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client.get(url).send().map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let bytes = resp.bytes().map_err(|e| e.to_string())?;
    Ok(bytes.to_vec())
}

/// Raw PCM f32le stereo stream from ffmpeg's stdout, as a rodio `Source`.
struct PcmSource {
    rx: Receiver<Vec<u8>>,
    pending: std::collections::VecDeque<f32>,
    token: u64,
    shared: Arc<Shared>,
}

impl PcmSource {
    fn new(rx: Receiver<Vec<u8>>, token: u64, shared: Arc<Shared>) -> Self {
        Self {
            rx,
            pending: std::collections::VecDeque::new(),
            token,
            shared,
        }
    }

    fn refill(&mut self) -> bool {
        if self.shared.token.load(Ordering::SeqCst) != self.token {
            return false;
        }
        let chunk = match self.rx.recv() {
            Ok(c) => c,
            Err(_) => return false,
        };
        let mut i = 0;
        while i + 4 <= chunk.len() {
            let s = f32::from_le_bytes([chunk[i], chunk[i + 1], chunk[i + 2], chunk[i + 3]]);
            self.pending.push_back(s);
            i += 4;
        }
        true
    }
}

impl Iterator for PcmSource {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pending.is_empty() && !self.refill() {
            return None;
        }
        self.pending.pop_front()
    }
}

impl Source for PcmSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> ChannelCount {
        ChannelCount::new(PCM_CHANNELS).unwrap()
    }
    fn sample_rate(&self) -> SampleRate {
        SampleRate::new(PCM_RATE).unwrap()
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}
