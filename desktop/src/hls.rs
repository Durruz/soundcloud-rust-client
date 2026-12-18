//! HLS support without ffmpeg's own HTTP stack.
//!
//! ffmpeg is unreliable at fetching SoundCloud's CDN directly in some
//! environments (proxies, TLS); `reqwest` however works fine. So for an HLS
//! stream we:
//! 1. fetch `playlist.m3u8` + `#EXT-X-MAP` init segments with reqwest;
//! 2. download all media segments in parallel with reqwest;
//! 3. rewrite the playlist to point at those local files;
//! 4. hand the local playlist to `ffmpeg -i <local>.m3u8 -f f32le -`.
//!
//! Progressive streams skip all of this and are decoded straight from memory.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::audio::{Shared, PCM_CHANNELS, PCM_RATE};

/// A fully-downloaded local playlist ready for ffmpeg.
#[derive(Debug, Clone)]
pub struct LocalHls {
    pub playlist: PathBuf,
    pub dir: PathBuf,
}

/// Parse an m3u8 into (`EXT-X-MAP` URIs, segment URIs) in playlist order.
fn parse_m3u8(text: &str, playlist_url: &str) -> (Vec<String>, Vec<String>) {
    let join = |u: &str| -> String {
        if u.starts_with("http") {
            u.to_string()
        } else if u.starts_with('/') {
            let host = playlist_url
                .split("//")
                .nth(1)
                .and_then(|r| r.split('/').next())
                .unwrap_or("");
            format!("https://{host}{u}")
        } else {
            let dir = playlist_url.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            format!("{dir}/{u}")
        }
    };
    let mut maps = Vec::new();
    let mut segs = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            if let Some(uri) = attr_uri(rest) {
                maps.push(join(&uri));
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            segs.push(join(line));
        }
    }
    (maps, segs)
}

fn attr_uri(attrs: &str) -> Option<String> {
    let i = attrs.find("URI=\"")?;
    let rest = &attrs[i + 5..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())
}

fn fetch_bytes(client: &reqwest::blocking::Client, url: &str) -> Result<Vec<u8>, String> {
    let resp = client.get(url).send().map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {} for {url}", resp.status()));
    }
    Ok(resp.bytes().map_err(|e| e.to_string())?.to_vec())
}

fn unique_dir() -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("sc-desktop-hls-{}-{n}", std::process::id()))
}

/// Download the whole HLS stream to a temp dir and return its local playlist.
/// Cancellable via `cancel.token != token`.
pub fn download_all(
    playlist_url: &str,
    cancel: &Arc<Shared>,
    token: u64,
) -> Result<LocalHls, String> {
    let client = http_client()?;
    let body = fetch_bytes(&client, playlist_url)?;
    let text = String::from_utf8_lossy(&body).to_string();
    let (maps, seg_urls) = parse_m3u8(&text, playlist_url);
    if seg_urls.is_empty() {
        return Err("HLS-плейлист не содержит сегментов".into());
    }
    let dir = unique_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let cancelled = || cancel.token.load(Ordering::SeqCst) != token;

    // init map(s)
    let mut map_names = Vec::new();
    for (i, m) in maps.iter().enumerate() {
        if cancelled() {
            let _ = fs::remove_dir_all(&dir);
            return Err("__cancel__".into());
        }
        let name = format!("map{i}.mp4");
        let bytes = fetch_bytes(&client, m)?;
        fs::write(dir.join(&name), &bytes).map_err(|e| e.to_string())?;
        map_names.push(name);
    }

    // segments in parallel
    let seg_count = seg_urls.len();
    let next = Arc::new(AtomicU64::new(0));
    let total = seg_count as u64;
    let err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let workers = total.min(8).max(1) as usize;
    let segs = Arc::new(seg_urls);
    let mut handles = Vec::new();
    for _ in 0..workers {
        let segs = segs.clone();
        let next = next.clone();
        let err = err.clone();
        let dir2 = dir.clone();
        let client2 = client.clone();
        let cancel_shared = cancel.clone();
        handles.push(std::thread::spawn(move || loop {
            if cancel_shared.token.load(Ordering::SeqCst) != token {
                return;
            }
            if err.lock().map(|g| g.is_some()).unwrap_or(true) {
                return;
            }
            let i = next.fetch_add(1, Ordering::SeqCst);
            if i >= total {
                return;
            }
            let url = &segs[i as usize];
            let name = format!("seg{i:05}.m4s");
            let path = dir2.join(&name);
            match fetch_bytes(&client2, url) {
                Ok(bytes) => {
                    if fs::write(&path, &bytes).is_err() {
                        *err.lock().unwrap() = Some("запись сегмента не удалась".into());
                        return;
                    }
                }
                Err(e) => {
                    *err.lock().unwrap() = Some(e);
                    return;
                }
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
    if let Some(e) = err.lock().ok().and_then(|g| g.clone()) {
        let _ = fs::remove_dir_all(&dir);
        return Err(e);
    }
    if cancelled() {
        let _ = fs::remove_dir_all(&dir);
        return Err("__cancel__".into());
    }

    // rewrite playlist -> local names
    let mut local = String::from("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:11\n");
    local.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
    for name in &map_names {
        local.push_str(&format!("#EXT-X-MAP:URI=\"{name}\"\n"));
    }
    let mut durations: Vec<String> = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("#EXTINF:").map(|d| d.to_string()))
        .collect();
    for i in 0..seg_count {
        if let Some(d) = durations.get(i) {
            local.push_str(&format!("#EXTINF:{d}\n"));
        }
        local.push_str(&format!("seg{i:05}.m4s\n"));
    }
    local.push_str("#EXT-X-ENDLIST\n");
    let playlist = dir.join("local.m3u8");
    fs::write(&playlist, local).map_err(|e| e.to_string())?;
    durations.clear();

    Ok(LocalHls { playlist, dir })
}

/// Spawn `ffmpeg -i <local playlist> -f f32le -ac 2 -ar 48000 -` and pump its
/// stdout into `tx`. The temp dir is removed once the pipe ends.
pub fn spawn_pcm(
    hls: &LocalHls,
    tx: Sender<Vec<u8>>,
    cancel: Arc<Shared>,
    token: u64,
    from: Duration,
) -> Result<Child, String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
    ];
    if from > Duration::ZERO {
        args.push("-ss".into());
        args.push(format!("{:.3}", from.as_secs_f64()));
    }
    args.extend([
        "-i".into(),
        hls.playlist.to_string_lossy().to_string(),
        "-f".into(),
        "f32le".into(),
        "-ac".into(),
        PCM_CHANNELS.to_string(),
        "-ar".into(),
        PCM_RATE.to_string(),
        "-".into(),
    ]);
    let mut child = Command::new("ffmpeg")
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("ffmpeg не запущен: {e} (для HLS-треков нужен ffmpeg в PATH)"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ffmpeg: no stdout".to_string())?;
    // The temp dir is removed by `AudioEngine::stop_current`/`Drop` (not
    // here) so the playlist stays available for seeking.
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            if cancel.token.load(Ordering::SeqCst) != token {
                break;
            }
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    Ok(child)
}

/// Removes the temp dir when dropped (e.g. cancelled before ffmpeg ended).
pub fn cleanup(hls: &LocalHls) {
    let _ = fs::remove_dir_all(&hls.dir);
}

#[allow(dead_code)]
fn _unused(_: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_map_and_segments() {
        let m3u8 = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"https://cdn/init.mp4?x=1\"\n#EXTINF:10.0,\nseg0.m4s?t=1\n#EXTINF:10.0,\nhttps://cdn/seg1.m4s\n#EXT-X-ENDLIST\n";
        let (maps, segs) = parse_m3u8(m3u8, "https://cdn/path/playlist.m3u8?e=1");
        assert_eq!(maps, vec!["https://cdn/init.mp4?x=1".to_string()]);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0], "https://cdn/path/seg0.m4s?t=1");
        assert_eq!(segs[1], "https://cdn/seg1.m4s");
    }

    #[test]
    fn parses_relative_playlist_without_map() {
        let m3u8 = "#EXTM3U\n#EXTINF:10,\na.ts\n#EXTINF:10,\n../b.ts\n";
        let (maps, segs) = parse_m3u8(m3u8, "https://host/dir/playlist.m3u8");
        assert!(maps.is_empty());
        assert_eq!(segs[0], "https://host/dir/a.ts");
    }

    /// Live test: decoding the downloaded playlist from an offset yields
    /// roughly the remaining audio (used by HLS seeking).
    #[test]
    #[ignore]
    fn live_seek_offset() {
        let url = std::env::var("SC_TEST_HLS_URL").expect("SC_TEST_HLS_URL");
        let shared = Arc::new(Shared::default());
        shared.token.store(1, Ordering::SeqCst);
        let local = download_all(&url, &shared, 1).expect("download");
        let bytes_per_sec = (PCM_RATE as usize) * (PCM_CHANNELS as usize) * 4;

        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let _child = spawn_pcm(&local, tx, shared.clone(), 1, Duration::from_secs(60))
            .expect("spawn ffmpeg at 60s");
        // read the first 4 s worth of PCM (or until ffmpeg ends)
        let want = bytes_per_sec * 4;
        let mut got = 0usize;
        while got < want {
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(chunk) => got += chunk.len(),
                Err(_) => break,
            }
        }
        assert!(
            got >= want,
            "expected >= {want} bytes after seeking to 60s, got {got}"
        );
        cleanup(&local);
    }

    /// Live test against SoundCloud: needs a real HLS URL as SC_TEST_HLS_URL.
    #[test]
    #[ignore]
    fn live_download_all() {
        let url = std::env::var("SC_TEST_HLS_URL").expect("SC_TEST_HLS_URL");
        let shared = Arc::new(Shared::default());
        shared.token.store(1, Ordering::SeqCst);
        let hls = download_all(&url, &shared, 1).expect("download");
        assert!(hls.playlist.exists());
        let files = fs::read_dir(&hls.dir).unwrap().count();
        assert!(files > 3, "expected segments, got {files} files");
        cleanup(&hls);
    }
}

/// Download an HLS stream (segments first, then ffmpeg) straight into `dest`.
/// Used by the "download track" button: ffmpeg cannot fetch the CDN playlist
/// itself here reliably, so we reuse the same local-playlist path as playback.
pub fn download_to_file(url: &str, dest: &str) -> Result<(), String> {
    let shared = Arc::new(Shared::default());
    shared.token.store(1, Ordering::SeqCst);
    let local = download_all(url, &shared, 1)?;
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-nostdin",
            "-i",
            local.playlist.to_str().unwrap_or(""),
            "-vn",
            dest,
        ])
        .status();
    let res = match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("ffmpeg завершился с кодом {s}")),
        Err(e) => Err(format!("ffmpeg: {e}")),
    };
    cleanup(&local);
    res
}
