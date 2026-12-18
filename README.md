# SoundCloud desktop client (Rust + egui)

Unofficial SoundCloud desktop app: browse, search and play tracks.

- `sc-api` — client for SoundCloud's internal v2 API (no API key: discovers the web `client_id`, OAuth 2.0 + PKCE).
- `sc` — CLI for the same API (`search`, `info`, `playlist`, `login`, `download`, …).
- `desktop` (`sc-desktop`) — egui/eframe GUI: search, playlists/users, queue, player, account.

## Build / run

```sh
cargo build --workspace
cargo run -p sc-desktop        # GUI
cargo run -p sc -- search "daft punk" --kind tracks
cargo test --workspace
```

`ffmpeg` must be in `PATH`: HLS streams are decoded through it (see below).
For HLS playback the segments are downloaded with `reqwest` (parallel, 8 threads) into a
temp dir, rewritten into a local `.m3u8`, and only then handed to `ffmpeg` — `ffmpeg`
itself fetches SoundCloud's CDN unreliably behind proxies.

## Features

- Search (all / tracks / users / playlists) with "load more" pagination.
- Open a playlist or a user's tracks (paginated), play any row with the whole list
  as the queue.
- Player: play/pause, prev/next, stop, seek (progressive from memory, HLS by restarting
  `ffmpeg -ss` on the downloaded playlist), volume, auto-advance.
- Cover art cached as textures (`t500x500`).
- DRM tracks (`*-encrypted-hls`, e.g. many major-label releases) are labelled and not played.
- Download the current track via `ffmpeg` (HLS is fetched through `reqwest` first).
- Account: OAuth login through the browser (PKCE, loopback `http://localhost:17422/callback`),
  manual access-token input, profile, listening history, logout.
- Settings persisted to `%APPDATA%/sc-desktop/settings.json` (theme, volume, and the token
  only when "Запомнить сессию" is ticked).
- Shortcuts: `Space` play/pause, `←`/`→` seek ±5 s.

## Layout

```
sc-api/src/    client.rs (endpoints), models.rs, stream.rs (stream classification),
               auth.rs (OAuth PKCE), error.rs
sc/src/        CLI
desktop/src/   main.rs (UI + app state), audio.rs (rodio engine), hls.rs (segments +
               ffmpeg), settings.rs
```

## Known limitations

- No media keys / tray icon / app icon yet.
- HLS seek restarts decoding, so there is a short (≈0.3 s) gap on seek.
- Likes, reposts and comments are read-only (no POST/DELETE helpers yet).
