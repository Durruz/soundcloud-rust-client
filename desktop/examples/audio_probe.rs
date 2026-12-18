//! Headless probe: checks audio device availability and that ffmpeg can decode
//! a *local* HLS playlist (produced by the app's reqwest-based downloader)
//! into raw PCM.
use std::io::Read;
use std::process::{Command, Stdio};

fn main() {
    let sink = rodio::DeviceSinkBuilder::open_default_sink();
    println!(
        "audio device: {:?}",
        sink.as_ref().map(|_| "ok").map_err(|e| e.to_string())
    );
    let playlist = std::env::args().nth(1).expect("local playlist path");
    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-i",
            &playlist,
            "-f",
            "f32le",
            "-ac",
            "2",
            "-ar",
            "48000",
            "-",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("ffmpeg");
    let mut out = child.stdout.take().unwrap();
    let mut total = 0usize;
    let mut buf = vec![0u8; 65536];
    loop {
        match out.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(_) => break,
        }
    }
    let _ = child.wait();
    println!("pcm bytes: {total}");
}
