//! SoundCloud OAuth 2.0 (authorization code + PKCE).
//!
//! Flow (matches the web player's `web_auth` bundle):
//! 1. Generate a PKCE verifier/challenge (S256) and `state`.
//! 2. Open `https://secure.soundcloud.com/authorize?client_id=..&redirect_uri=..&response_type=code&code_challenge=..&code_challenge_method=S256&state=..`
//! 3. The browser redirects to `redirect_uri?code=..&state=..`.
//! 4. Exchange the code at `https://api-auth.soundcloud.com/oauth/token`:
//!    `grant_type=authorization_code&code=..&code_verifier=..&redirect_uri=..&client_id=..`
//!
//! The resulting access token is passed to [`crate::SoundCloudClient::set_token`].
//! Note: SoundCloud's web client uses `client_id` of the public web app, so
//! the token is a regular web-session token (as extracted from the browser).

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use sha2::{Digest, Sha256};

pub const AUTHORIZE_URL: &str = "https://secure.soundcloud.com/authorize";
pub const TOKEN_URL: &str = "https://api-auth.soundcloud.com/oauth/token";
/// Loopback redirect used by the desktop client; the app listens on this port.
pub const REDIRECT_URI: &str = "http://localhost:17422/callback";

#[derive(Debug, Clone)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
    pub state: String,
}

fn random_urlsafe(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

/// New PKCE pair + random `state`.
pub fn new_pkce() -> Pkce {
    let verifier = random_urlsafe(48);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(digest);
    let state = random_urlsafe(16);
    Pkce {
        verifier,
        challenge,
        state,
    }
}

/// URL to open in the system browser.
pub fn authorize_url(client_id: &str, redirect_uri: &str, pkce: &Pkce) -> String {
    let mut u = reqwest::Url::parse(AUTHORIZE_URL).expect("authorize url");
    u.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &pkce.state);
    u.to_string()
}

/// Extract `code` from the callback URL (`http://localhost:...?code=..&state=..`).
/// Returns `(code, state)`; errors if the callback carried an `error` param.
pub fn parse_callback(url: &str) -> std::result::Result<(String, Option<String>), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
    let mut code = None;
    let mut state = None;
    let mut error = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.to_string()),
            "state" => state = Some(v.to_string()),
            "error" => error = Some(v.to_string()),
            "error_description" if error.is_none() => error = Some(v.to_string()),
            _ => {}
        }
    }
    if let Some(e) = error {
        return Err(e);
    }
    code.map(|c| (c, state))
        .ok_or_else(|| "callback has no `code` parameter".to_string())
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<i64>,
    #[serde(default)]
    pub scope: Option<String>,
}

/// Exchange an authorization code for an access token.
pub fn exchange_code(
    client_id: &str,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> crate::Result<TokenResponse> {
    let http = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()?;
    let resp = http
        .post(TOKEN_URL)
        .header(
            "Content-Type",
            "application/x-www-form-urlencoded; charset=UTF-8",
        )
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect_uri),
            ("client_id", client_id),
        ])
        .send()?;
    let status = resp.status();
    let body = resp.text()?;
    if !status.is_success() {
        return Err(crate::Error::Http {
            status: status.as_u16(),
            url: TOKEN_URL.to_string(),
            body: body.chars().take(300).collect(),
        });
    }
    Ok(serde_json::from_str(&body)?)
}

/// Refresh an expired access token.
pub fn refresh_token(client_id: &str, refresh: &str) -> crate::Result<TokenResponse> {
    let http = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()?;
    let resp = http
        .post(TOKEN_URL)
        .header(
            "Content-Type",
            "application/x-www-form-urlencoded; charset=UTF-8",
        )
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
            ("client_id", client_id),
        ])
        .send()?;
    let status = resp.status();
    let body = resp.text()?;
    if !status.is_success() {
        return Err(crate::Error::Http {
            status: status.as_u16(),
            url: TOKEN_URL.to_string(),
            body: body.chars().take(300).collect(),
        });
    }
    Ok(serde_json::from_str(&body)?)
}

/// Minimal loopback HTTP server on `127.0.0.1:port` that waits for the OAuth
/// callback and returns the full callback URL. Runs one request, then exits.
pub fn wait_for_callback(
    port: u16,
    expected_state: &str,
    timeout: std::time::Duration,
) -> crate::Result<String> {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind(("127.0.0.1", port))?;
    listener.set_nonblocking(true)?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false)?;
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf)?;
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let url = format!("http://localhost:{port}{path}");
                let ok = match parse_callback(&url) {
                    Ok((_, state)) => state.as_deref() == Some(expected_state),
                    Err(_) => false,
                };
                let body = if ok {
                    "<html><body><h3>Mecode SoundCloud: вход выполнен.</h3>\
                     <p>Можно закрыть эту вкладку.</p></body></html>"
                } else {
                    "<html><body><h3>Ошибка входа.</h3></body></html>"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(), body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                if ok {
                    return Ok(url);
                }
                // keep waiting for the real callback
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return Err(crate::Error::AuthRequired);
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => return Err(e.into()),
        }
    }
}
