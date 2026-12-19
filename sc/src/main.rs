use std::env;
use std::process;

use sc_api::{ResourceId, SearchItem, SoundCloudClient};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut cmd = "".to_string();
    let mut rest: Vec<String> = vec![];

    // very small arg parser: single subcommand + flags + positional
    if let Some(a) = args.first() {
        cmd = a.clone();
        rest = args[1..].to_vec();
    }

    let mut token: Option<String> = None;
    let mut as_json = false;
    let mut limit: Option<usize> = None;
    let mut kind: Option<String> = None;
    let mut out: Option<String> = None;
    let mut threaded = false;
    let mut pos: Vec<String> = vec![];
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => as_json = true,
            "--token" => token = Some(it.next().expect("token value").clone()),
            "-n" | "--limit" => limit = it.next().and_then(|v| v.parse().ok()),
            "--kind" => kind = it.next().cloned(),
            "-o" | "--out" => out = it.next().cloned(),
            "--threaded" => threaded = true,
            _ => pos.push(a.clone()),
        }
    }

    if cmd.is_empty() || cmd == "help" || cmd == "--help" || cmd == "-h" {
        print_help();
        return;
    }

    if let Err(e) = run(&cmd, &pos, &token, as_json, limit, kind, out, threaded) {
        eprintln!("error: {e}");
        process::exit(1);
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    cmd: &str,
    pos: &[String],
    token: &Option<String>,
    as_json: bool,
    limit: Option<usize>,
    kind: Option<String>,
    out: Option<String>,
    threaded: bool,
) -> sc_api::Result<()> {
    let client = SoundCloudClient::default();
    if let Some(t) = token {
        client.set_token(Some(t.clone()));
    }
    let res_id = |i: usize| -> Result<ResourceId, sc_api::Error> {
        pos.get(i)
            .map(|s| ResourceId::from(s.as_str()))
            .ok_or(sc_api::Error::Unresolvable)
    };

    match cmd {
        "search" => {
            let q = pos.first().ok_or(sc_api::Error::Unresolvable)?;
            let n = limit.unwrap_or(25);
            let items = client.search(q, kind.as_deref(), Some(n), None)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&items).unwrap());
            } else {
                for i in &items {
                    match i {
                        SearchItem::Track(t) => print_track_line(t, "TRACK"),
                        SearchItem::User(u) => {
                            println!(
                                "USER     @{:<24} {}",
                                u.basic.username.as_deref().unwrap_or("?"),
                                u.basic.permalink_url.as_deref().unwrap_or("")
                            );
                        }
                        SearchItem::Playlist(p) => {
                            println!(
                                "PLAYLIST {:#<44} ({} tracks) {}",
                                p.title,
                                p.track_count.unwrap_or(0),
                                p.permalink_url.as_deref().unwrap_or("")
                            );
                        }
                    }
                }
            }
        }
        "feed" => {
            let n = limit.unwrap_or(25);
            let page = client.feed_page(Some(n))?;
            for it in &page.items {
                if let SearchItem::Track(t) = it {
                    print_track_line(t, "TRACK");
                }
            }
            if page.next.is_some() {
                println!("(more available — use 'search' for specifics)");
            }
        }
        "tag" => {
            let tag = pos.first().ok_or(sc_api::Error::Unresolvable)?;
            for t in client.tag_tracks(tag, limit, None)? {
                print_track_line(&t, "TRACK")
            }
        }
        "track" => {
            let id = res_id(0)?;
            let t = client.get_track(id)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&t).unwrap());
            } else {
                println!("Title:      {}", t.track.title);
                println!("Id:         {}", t.track.id);
                if let Some(u) = t.user.as_ref() {
                    let name = u
                        .username
                        .as_deref()
                        .map(|x| format!("@{x}"))
                        .or_else(|| u.full_name.clone())
                        .unwrap_or_default();
                    println!("Artist:     {name}");
                }
                if let Some(g) = &t.track.genre {
                    println!("Genre:      {g}");
                }
                println!("Duration:   {}", fmt_ms(t.track.duration));
                println!(
                    "Plays:      {}",
                    t.track
                        .playback_count
                        .map(|v| v.to_string())
                        .unwrap_or_default()
                );
                println!(
                    "Likes:      {}",
                    t.track
                        .likes_count
                        .map(|v| v.to_string())
                        .unwrap_or_default()
                );
                println!(
                    "Reposts:    {}",
                    t.track
                        .reposts_count
                        .map(|v| v.to_string())
                        .unwrap_or_default()
                );
                if let Some(a) = &t.track.artwork_url {
                    println!("Cover:      {a}");
                }
                match t.track.stream_url() {
                    Some(u) => println!("Stream:     {u}"),
                    None => println!("Stream:     (none)"),
                }
                println!("URL:        {}", t.track.permalink_url);
            }
        }
        "comments" => {
            let id = res_id(0)?;
            for c in client.track_comments(id, threaded)? {
                let body = c
                    .get("body")
                    .and_then(|b| b.as_str())
                    .unwrap_or("")
                    .chars()
                    .take(120)
                    .collect::<String>();
                let user = c
                    .pointer("/user/username")
                    .and_then(|u| u.as_str())
                    .unwrap_or("?");
                println!("@{user}: {body}");
            }
        }
        "user" => {
            let id = res_id(0)?;
            let u = client.get_user(id)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&u).unwrap());
            } else {
                println!(
                    "Name:       {} {}",
                    u.basic.full_name.as_deref().unwrap_or(""),
                    u.basic
                        .username
                        .as_deref()
                        .map(|x| format!("@{x}"))
                        .unwrap_or_default()
                );
                println!(
                    "Followers:  {}",
                    u.followers_count.map(|v| v.to_string()).unwrap_or_default()
                );
                println!(
                    "Tracks:     {}",
                    u.track_count.map(|v| v.to_string()).unwrap_or_default()
                );
                println!(
                    "Playlists:  {}",
                    u.playlist_count.map(|v| v.to_string()).unwrap_or_default()
                );
                println!(
                    "URL:        {}",
                    u.basic.permalink_url.as_deref().unwrap_or("")
                );
            }
        }
        "tracks" => {
            let id = res_id(0)?;
            for t in client.user_tracks(id, limit, None)? {
                print_track_line(&t, "TRACK");
            }
        }
        "playlists" => {
            let id = res_id(0)?;
            for p in client.user_playlists(id, limit, None)? {
                println!(
                    "PLAYLIST {:#44} ({} tracks) {}",
                    p.title,
                    p.track_count.unwrap_or(0),
                    p.permalink_url.as_deref().unwrap_or("")
                );
            }
        }
        "playlist" | "album" => {
            let id = res_id(0)?;
            for (i, t) in client.playlist_tracks(id)?.iter().enumerate() {
                println!("{:>3}. {}", i + 1, t.track.title);
                println!(
                    "     {}  {}",
                    fmt_ms(t.track.duration),
                    t.track.permalink_url
                );
            }
        }
        "stream" | "url" => {
            let id = res_id(0)?;
            println!("{}", client.stream_url(id)?);
        }
        "info" => {
            let id = res_id(0)?;
            let si = client.stream_info(id)?;
            println!("kind:    {:?}", si.kind);
            println!("preset:  {}", si.preset);
            println!("quality: {}", si.quality.as_deref().unwrap_or("-"));
            println!(
                "url:     {}",
                if si.url.is_empty() { "(none)" } else { &si.url }
            );
        }
        "login" => {
            let cid = SoundCloudClient::resolve_client_id()?;
            let pkce = sc_api::auth::new_pkce();
            let url = sc_api::auth::authorize_url(&cid, sc_api::auth::REDIRECT_URI, &pkce);
            println!(
                "Open in browser:
{url}
(waiting for callback on :17422, 5 min)"
            );
            let cb = sc_api::auth::wait_for_callback(
                17422,
                &pkce.state,
                std::time::Duration::from_secs(300),
            )?;
            let (code, _) = sc_api::auth::parse_callback(&cb).map_err(|e| sc_api::Error::Http {
                status: 400,
                url: cb.clone(),
                body: e,
            })?;
            let tok = sc_api::auth::exchange_code(
                &cid,
                &code,
                &pkce.verifier,
                sc_api::auth::REDIRECT_URI,
            )?;
            println!("access_token: {}", tok.access_token);
        }
        "searchpage" => {
            let q = pos.first().ok_or(sc_api::Error::Unresolvable)?;
            let page = client.search_page(q, kind.as_deref(), limit.or(Some(5)), None)?;
            println!(
                "items: {}  next: {:?}",
                page.items.len(),
                page.next.is_some()
            );
            if let Some(n) = &page.next {
                let p2 = client.next_page::<SearchItem>(n)?;
                println!("page2: {} items", p2.items.len());
            }
        }
        "download" => {
            let id = res_id(0)?;
            let track = client.get_track(id)?;
            let url = client.stream_url_for_track(&track)?;
            let dest_name = track
                .track
                .title
                .chars()
                .map(|c| {
                    if c.is_whitespace() || c.is_ascii_punctuation() {
                        '_'
                    } else {
                        c
                    }
                })
                .collect::<String>();
            let dest = out.clone().unwrap_or_else(|| format!("{dest_name}.m4a"));
            download_with_ffmpeg(&url, &dest).map_err(|e| sc_api::Error::Http {
                status: 1,
                url: String::new(),
                body: e,
            })?;
            println!("saved: {dest}");
        }
        "me" => {
            let u = client.me()?;
            println!(
                "@{} {} ({}",
                u.basic.username.as_deref().unwrap_or("?"),
                u.basic.full_name.as_deref().unwrap_or(""),
                u.basic.permalink_url.as_deref().unwrap_or("")
            );
        }
        "id" => {
            println!("{}", SoundCloudClient::resolve_client_id()?);
        }
        "like" | "unlike" => {
            let id = res_id(0)?;
            if cmd == "like" {
                client.like_track(id.clone())?;
                println!("liked {id}");
            } else {
                client.unlike_track(id.clone())?;
                println!("unliked {id}");
            }
        }
        "repost" | "unrepost" => {
            let id = res_id(0)?;
            if cmd == "repost" {
                client.repost_track(id.clone())?;
                println!("reposted {id}");
            } else {
                client.unrepost_track(id.clone())?;
                println!("unreposted {id}");
            }
        }
        "commentpost" => {
            let first = pos.first().map(|s| s.as_str()).unwrap_or("");
            let text = pos[1..].join(" ");
            if first.is_empty() || text.is_empty() {
                eprintln!("usage: sc commentpost <id|url> <text>");
                return Ok(());
            }
            let id = res_id(0)?;
            let cid = client.post_comment(id, &text)?;
            println!("comment posted (id {cid})");
        }
        "commentdel" => {
            let id = res_id(0)?;
            client.delete_comment(id.clone())?;
            println!("comment {id} deleted");
        }
        "follow" | "unfollow" => {
            let id = res_id(0)?;
            if cmd == "follow" {
                client.follow_user(id.clone())?;
                println!("followed {id}");
            } else {
                client.unfollow_user(id.clone())?;
                println!("unfollowed {id}");
            }
        }
        other => {
            eprintln!("unknown command: {other}");
            print_help();
        }
    }
    Ok(())
}

fn fmt_ms(ms: i64) -> String {
    let s = (ms / 1000).max(0);
    if s >= 3600 {
        format!("{}:{}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn download_with_ffmpeg(url: &str, dest: &str) -> Result<(), String> {
    let out = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i", url, dest])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr)
            .chars()
            .take(400)
            .collect::<String>());
    }
    Ok(())
}

fn print_track_line(t: &sc_api::Track, tag: &str) {
    let artist = t
        .user
        .as_ref()
        .and_then(|u| u.username.as_deref().map(|x| format!("@{x}")))
        .or_else(|| t.user.as_ref().and_then(|u| u.full_name.clone()))
        .unwrap_or_default();
    println!(
        "{tag} {:#44} {}  {}  {}",
        t.track.title,
        artist,
        fmt_ms(t.track.duration),
        t.track.permalink_url
    );
}
fn print_help() {
    println!(
        "sc — SoundCloud terminal client (unofficial v2 API, no key)

Usage:
  sc search <query> [--kind tracks|users|playlists|albums] [-n 25] [--json]
  sc feed [-n 25]            # personalized feed (default track stream)
  sc tag <tag> [-n 25]
  sc track <id|url|user/title> [--json]
  sc comments <id|url> [--threaded]
  sc user <id|username|url> [--json]
  sc tracks <user> [-n 25]
  sc playlists <user> [-n 25]
  sc playlist <id|url>        # full tracklist of a playlist
  sc stream <id|url>          # print direct stream url
  sc info <id|url>            # stream kind/quality + url
  sc login                    # OAuth via browser (opens no window itself)
  sc searchpage <q>           # test pagination
  sc download <id|url> [-o out.m4a]   # ffmpeg -> m4a
  sc me --token <oauth>
  sc like <id|url> --token <t>     # like a track
  sc unlike <id|url> --token <t>
  sc repost <id|url> --token <t>
  sc unrepost <id|url> --token <t>
  sc follow <user> --token <t>
  sc unfollow <user> --token <t>
  sc commentpost <track> <text...> --token <t>
  sc commentdel <comment-id> --token <t>
  sc id                       # print discovered client_id

Options:
  --json        raw JSON output
  --token <t>   OAuth token (for 'me', protected downloads)
  -n, --limit N max items (default 25)"
    );
}
