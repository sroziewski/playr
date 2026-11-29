//! "Native" Spotify: songs play in the Spotify app on this computer, steered through Spotify's
//! Web API, instead of in playr. Spotify refuses its song keys to unofficial players (see
//! [`crate::spotify_audio`]), so its own app is the only way to its sound; playr starts the app
//! (hidden) when it is not running and tells it what to play.
//!
//! The Web API needs a developer app of the user's own (developer.spotify.com): its client id
//! and redirect address are read from `spotify/web-api.json` in playr's data folder, never kept
//! in the code. Signing in is Spotify's browser login with PKCE (no client secret); the refresh
//! token is kept in `spotify/web-api-token.json`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::spotify::{self, Kind};

/// Where the Web API and the accounts service are; tests point these at local servers.
pub const API_ENV: &str = "PLAYR_SPOTIFY_WEB_API";
pub const ACCOUNTS_ENV: &str = "PLAYR_SPOTIFY_ACCOUNTS";
const API_URL: &str = "https://api.spotify.com";
const ACCOUNTS_URL: &str = "https://accounts.spotify.com";
/// `PLAYR_SPOTIFY_APP=<program>` starts that instead of the Spotify app; `none` starts
/// nothing (tests).
pub const APP_ENV: &str = "PLAYR_SPOTIFY_APP";
/// Set to anything: the sign-in does not open the browser (tests call the redirect themselves).
pub const NO_BROWSER_ENV: &str = "PLAYR_SPOTIFY_WEB_NO_BROWSER";

pub const SCOPES: &str = "user-read-playback-state user-modify-playback-state user-read-currently-playing";
pub const SIGN_IN_DEADLINE: Duration = Duration::from_secs(300);
/// How long a freshly started Spotify app may take to show up as a player.
const APP_START_WAIT: Duration = Duration::from_secs(25);
const ANSWER_LIMIT: u64 = 1 << 20;

pub const PREMIUM_NEEDED: &str = "Spotify Premium is needed to play in the Spotify app from playr";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub client_id: String,
    pub redirect_uri: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub access: String,
    pub refresh: String,
    /// Unix seconds.
    pub expires_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    /// No developer app configured; the text says what is missing.
    NoApp(String),
    SignedOut,
    Waiting,
    SignedIn,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Previous,
    Pause,
    Resume,
    Next,
}

fn dir() -> Option<PathBuf> {
    crate::youtube::data_dir().map(|d| d.join("spotify"))
}

pub fn config_path() -> Option<PathBuf> {
    dir().map(|d| d.join("web-api.json"))
}

fn token_path() -> Option<PathBuf> {
    dir().map(|d| d.join("web-api-token.json"))
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

fn now_unix() -> u64 {
    crate::cookies::now_unix()
}

/// Reads `web-api.json`: `client_id` (32 hex digits from the developer dashboard) and
/// `redirect_uri` (a `http://127.0.0.1:<port>/...` address registered with the app).
pub fn parse_config(text: &str) -> Result<Config, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("it is not JSON ({e})"))?;
    let field = |k: &str| v.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let client_id = field("client_id").ok_or("it has no client_id")?;
    if client_id.len() != 32 || !client_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("its client_id is not the 32 letters and digits the developer dashboard shows".into());
    }
    let redirect_uri = field("redirect_uri").ok_or("it has no redirect_uri")?;
    redirect_port(&redirect_uri).ok_or("its redirect_uri is not a http://127.0.0.1:<port>/… address")?;
    Ok(Config { client_id, redirect_uri })
}

/// The local port of a `http://127.0.0.1:<port>/path` redirect address.
pub fn redirect_port(uri: &str) -> Option<u16> {
    let rest = uri.strip_prefix("http://127.0.0.1:")?;
    let port = rest.split(['/', '?']).next()?;
    port.parse().ok().filter(|p| *p != 0)
}

fn redirect_path(uri: &str) -> &str {
    let rest = uri.strip_prefix("http://").unwrap_or(uri);
    rest.find('/').map_or("/", |i| &rest[i..])
}

/// The developer app's settings; re-read only when the file changed (the window asks every
/// frame).
pub fn config() -> Result<Config, String> {
    type Read = (PathBuf, std::time::SystemTime, Result<Config, String>);
    static CACHE: Mutex<Option<Read>> = Mutex::new(None);
    let path = config_path().ok_or("playr has no data folder")?;
    let missing = || format!("Native needs a Spotify developer app: put its client_id and redirect_uri in {}", path.display());
    let modified = std::fs::metadata(&path).and_then(|m| m.modified()).map_err(|_| missing())?;
    let mut cache = CACHE.lock().unwrap();
    if let Some((p, at, result)) = cache.as_ref()
        && *p == path
        && *at == modified
    {
        return result.clone();
    }
    let result = std::fs::read_to_string(&path)
        .map_err(|_| missing())
        .and_then(|text| parse_config(&text).map_err(|e| format!("{} cannot be used: {e}", path.display())));
    *cache = Some((path, modified, result.clone()));
    result
}

/// Base64 without padding, with `-` and `_` (what PKCE and URLs use).
pub fn base64url(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// PKCE's S256 challenge of `verifier`.
pub fn challenge(verifier: &str) -> String {
    base64url(&Sha256::digest(verifier.as_bytes()))
}

/// 64 unreserved characters from the operating system's randomness (std seeds each
/// `RandomState` from it).
fn random_text() -> String {
    use std::hash::{BuildHasher, Hasher};
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    (0..64)
        .map(|i| {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_usize(i);
            ABC[(h.finish() % ABC.len() as u64) as usize] as char
        })
        .collect()
}

/// `application/x-www-form-urlencoded` / query-string escaping.
pub fn form_escape(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", form_escape(k), form_escape(v))).collect::<Vec<_>>().join("&")
}

pub fn authorize_url(accounts: &str, cfg: &Config, challenge: &str, state: &str) -> String {
    format!(
        "{}/authorize?{}",
        accounts.trim_end_matches('/'),
        form(&[
            ("client_id", &cfg.client_id),
            ("response_type", "code"),
            ("redirect_uri", &cfg.redirect_uri),
            ("code_challenge_method", "S256"),
            ("code_challenge", challenge),
            ("scope", SCOPES),
            ("state", state),
        ])
    )
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => match std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                Some(v) => {
                    out.push(v);
                    i += 2;
                }
                None => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A request to the redirect address that is not this sign-in's answer (a stray or forged
/// one): turned away, while the sign-in goes on waiting.
pub const FOREIGN_ANSWER: &str = "the sign-in answer did not belong to this sign-in";

/// The authorization code from the browser's request to the redirect address (its first line,
/// `GET /callback?code=…&state=… HTTP/1.1`). `Ok(None)`: a request for something else (the
/// browser's icon), to be answered and waited past.
pub fn parse_callback(request_line: &str, path: &str, state: &str) -> Result<Option<String>, String> {
    let target = request_line.split_whitespace().nth(1).unwrap_or("");
    let (at, query) = target.split_once('?').unwrap_or((target, ""));
    if at != path {
        return Ok(None);
    }
    let params: Vec<(String, String)> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (unescape(k), unescape(v))
        })
        .collect();
    let get = |k: &str| params.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    if get("state") != Some(state) {
        return Err(FOREIGN_ANSWER.into());
    }
    if let Some(error) = get("error") {
        return Err(if error == "access_denied" { "the sign-in was declined".into() } else { format!("Spotify refused the sign-in ({error})") });
    }
    get("code").filter(|c| !c.is_empty()).map(|c| Some(c.to_string())).ok_or_else(|| "the sign-in answer had no code".into())
}

/// The accounts service's answer to a code or refresh-token request. A refresh answer may
/// leave out the refresh token: the old one (`previous_refresh`) stays good then.
pub fn parse_token(answer: &str, now: u64, previous_refresh: Option<&str>) -> Result<Token, String> {
    let v: Value = serde_json::from_str(answer).map_err(|_| "Spotify's sign-in service sent an unreadable answer".to_string())?;
    if let Some(e) = v.get("error").and_then(Value::as_str) {
        let what = v.get("error_description").and_then(Value::as_str).unwrap_or(e);
        return Err(format!("Spotify refused the sign-in ({what})"));
    }
    let access = v.get("access_token").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or("Spotify's answer had no access token")?;
    let refresh = v
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(previous_refresh)
        .ok_or("Spotify's answer had no refresh token")?;
    let expires_in = v.get("expires_in").and_then(Value::as_u64).unwrap_or(3600);
    Ok(Token { access: access.into(), refresh: refresh.into(), expires_at: now.saturating_add(expires_in) })
}

fn token_json(t: &Token) -> String {
    json!({ "access_token": t.access, "refresh_token": t.refresh, "expires_at": t.expires_at }).to_string()
}

pub fn parse_saved_token(text: &str) -> Option<Token> {
    let v: Value = serde_json::from_str(text).ok()?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    Some(Token { access: s("access_token").unwrap_or_default(), refresh: s("refresh_token")?, expires_at: v.get("expires_at").and_then(Value::as_u64).unwrap_or(0) })
}

/// The Spotify app's player on this computer, from `GET /v1/me/player/devices`: a computer
/// named like this one (the app's default device name). Browser players are computers too,
/// but named "Web Player (…)", so they are passed over.
pub fn pick_device(answer: &str, host: &str) -> Option<String> {
    if host.trim().is_empty() {
        return None;
    }
    let v: Value = serde_json::from_str(answer).ok()?;
    v.get("devices")?
        .as_array()?
        .iter()
        .filter(|d| d.get("type").and_then(Value::as_str).is_some_and(|t| t.eq_ignore_ascii_case("computer")))
        .filter(|d| !d.get("is_restricted").and_then(Value::as_bool).unwrap_or(false))
        .filter(|d| d.get("name").and_then(Value::as_str).is_some_and(|n| n.trim().eq_ignore_ascii_case(host.trim())))
        .find_map(|d| d.get("id").and_then(Value::as_str))
        .map(str::to_string)
}

/// The `PUT /v1/me/player/play` body for a Spotify link: a song or episode alone, or a whole
/// album, playlist, artist or show.
pub fn play_body(url: &str) -> Result<String, String> {
    let (kind, id) = spotify::parse_url(url).ok_or("not a Spotify link")?;
    let uri = format!("spotify:{}:{id}", kind.path());
    Ok(match kind {
        Kind::Track | Kind::Episode => json!({ "uris": [uri] }),
        Kind::Album | Kind::Playlist | Kind::Artist | Kind::Show => json!({ "context_uri": uri }),
    }
    .to_string())
}

/// What to tell the user about a refused Web API request.
pub fn api_error(status: u16, answer: &str) -> String {
    let v: Value = serde_json::from_str(answer).unwrap_or(Value::Null);
    let reason = v.pointer("/error/reason").and_then(Value::as_str).unwrap_or("");
    let message = v.pointer("/error/message").and_then(Value::as_str).unwrap_or("");
    match (status, reason) {
        (403, "PREMIUM_REQUIRED") => PREMIUM_NEEDED.into(),
        (404, _) => "the Spotify app is not ready to play (no active player)".into(),
        (429, _) => "Spotify asks to slow down; try again in a moment".into(),
        _ if !message.is_empty() => format!("Spotify refused it ({status}: {message})"),
        _ => format!("Spotify refused it ({status})"),
    }
}

/// The computer's name, which the Spotify app uses as its player's name.
pub fn host_name() -> String {
    std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_default()
}

/// The names the Spotify app's player may carry: `COMPUTERNAME` is cut to 15 characters, so
/// the full (DNS) host name is tried too.
fn host_names() -> Vec<String> {
    let mut names = vec![host_name()];
    #[cfg(windows)]
    if std::env::var_os("COMPUTERNAME").is_some_and(|n| n.len() >= 15) {
        use windows_sys::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        if unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut len) } != 0 {
            names.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
    }
    names
}

fn find_device(answer: &str, names: &[String]) -> Option<String> {
    names.iter().find_map(|n| pick_device(answer, n))
}

// ---------------------------------------------------------------------------------------------
// Network and state.

static STATE: Mutex<Option<Link>> = Mutex::new(None);
static TOKEN: Mutex<Option<Token>> = Mutex::new(None);
static WAITING: AtomicBool = AtomicBool::new(false);
static CANCELLED: AtomicBool = AtomicBool::new(false);
/// Serialises the token refresh, so two requests at once do not both spend the refresh token.
static REFRESHING: Mutex<()> = Mutex::new(());

pub fn state() -> Link {
    if WAITING.load(Ordering::SeqCst) {
        return Link::Waiting;
    }
    if let Err(e) = config() {
        return Link::NoApp(e);
    }
    let mut state = STATE.lock().unwrap();
    state.get_or_insert_with(|| if saved_token().is_some() { Link::SignedIn } else { Link::SignedOut }).clone()
}

fn set_state(s: Link) {
    *STATE.lock().unwrap() = Some(s);
}

pub fn signed_in() -> bool {
    state() == Link::SignedIn
}

fn saved_token() -> Option<Token> {
    if let Some(t) = TOKEN.lock().unwrap().clone() {
        return Some(t);
    }
    let t = parse_saved_token(&std::fs::read_to_string(token_path()?).ok()?)?;
    *TOKEN.lock().unwrap() = Some(t.clone());
    Some(t)
}

fn save_token(t: &Token) -> Result<(), String> {
    let path = token_path().ok_or("playr has no data folder")?;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("cannot keep the sign-in ({e})"))?;
    }
    std::fs::write(&path, token_json(t)).map_err(|e| format!("cannot keep the sign-in ({e})"))?;
    *TOKEN.lock().unwrap() = Some(t.clone());
    Ok(())
}

fn forget_token() {
    *TOKEN.lock().unwrap() = None;
    if let Some(p) = token_path() {
        let _ = std::fs::remove_file(p);
    }
}

pub fn sign_out() {
    forget_token();
    set_state(Link::SignedOut);
}

fn post_form(url: &str, body: &str) -> Result<(u16, String), String> {
    let resp = crate::privacy::fetch(url, |a| {
        crate::dash::agent_with(a.https_only)
            .post(&a.url)
            .config()
            .http_status_as_error(false)
            .build()
            .header("Content-Type", "application/x-www-form-urlencoded")
            .send(body)
            .map_err(|e| format!("cannot reach Spotify: {e}"))
    })?;
    read_answer(resp)
}

fn read_answer(resp: ureq::http::Response<ureq::Body>) -> Result<(u16, String), String> {
    let status = resp.status().as_u16();
    let mut raw = Vec::new();
    resp.into_body().into_reader().take(ANSWER_LIMIT).read_to_end(&mut raw).map_err(|e| format!("cannot read Spotify's answer: {e}"))?;
    Ok((status, String::from_utf8_lossy(&raw).into_owned()))
}

fn api(method: &str, path: &str, token: &str, body: Option<&str>) -> Result<(u16, String), String> {
    let url = format!("{}{path}", env_or(API_ENV, API_URL).trim_end_matches('/'));
    let resp = crate::privacy::fetch(&url, |a| {
        let agent = crate::dash::agent_with(a.https_only);
        let auth = format!("Bearer {token}");
        let sent = match method {
            "GET" => agent.get(&a.url).config().http_status_as_error(false).build().header("Authorization", &auth).call(),
            "PUT" => agent
                .put(&a.url)
                .config()
                .http_status_as_error(false)
                .build()
                .header("Authorization", &auth)
                .header("Content-Type", "application/json")
                .send(body.unwrap_or("")),
            _ => agent
                .post(&a.url)
                .config()
                .http_status_as_error(false)
                .build()
                .header("Authorization", &auth)
                .header("Content-Type", "application/json")
                .send(body.unwrap_or("")),
        };
        sent.map_err(|e| format!("cannot reach Spotify: {e}"))
    })?;
    read_answer(resp)
}

/// A usable access token, refreshed when it is about to run out. A refresh token Spotify no
/// longer accepts signs out.
fn access_token(force_refresh: bool) -> Result<String, String> {
    let _one = REFRESHING.lock().unwrap();
    let t = saved_token().ok_or("not signed in to Spotify for Native")?;
    if !force_refresh && !t.access.is_empty() && t.expires_at > now_unix() + 60 {
        return Ok(t.access);
    }
    let cfg = config()?;
    let url = format!("{}/api/token", env_or(ACCOUNTS_ENV, ACCOUNTS_URL).trim_end_matches('/'));
    let (status, answer) = post_form(&url, &form(&[("grant_type", "refresh_token"), ("refresh_token", &t.refresh), ("client_id", &cfg.client_id)]))?;
    match parse_token(&answer, now_unix(), Some(&t.refresh)) {
        Ok(fresh) => {
            save_token(&fresh)?;
            Ok(fresh.access)
        }
        Err(e) if status == 400 || status == 401 => {
            forget_token();
            set_state(Link::Failed(format!("{e}; sign in again")));
            Err(format!("{e}; sign in again"))
        }
        Err(e) => Err(e),
    }
}

/// A Web API request with a token refreshed once if Spotify turns the current one down.
fn api_authed(method: &str, path: &str, body: Option<&str>) -> Result<(u16, String), String> {
    let (status, answer) = api(method, path, &access_token(false)?, body)?;
    if status == 401 {
        return api(method, path, &access_token(true)?, body);
    }
    Ok((status, answer))
}

/// Opens Spotify's login in the browser and waits (blocking) for its redirect to the local
/// address, then exchanges the code for tokens. Ends early on [`cancel_sign_in`] or after
/// [`SIGN_IN_DEADLINE`].
pub fn sign_in() -> Result<(), String> {
    sign_in_with(&random_text(), &random_text(), SIGN_IN_DEADLINE)
}

/// [`sign_in`] with its random `state` and PKCE `verifier` and its deadline given; for tests,
/// which must know them to answer as Spotify would.
pub fn sign_in_with(state: &str, verifier: &str, deadline: Duration) -> Result<(), String> {
    if WAITING.swap(true, Ordering::SeqCst) {
        return Err("already waiting for the browser".into());
    }
    CANCELLED.store(false, Ordering::SeqCst);
    let result = sign_in_inner(state, verifier, deadline);
    match &result {
        Ok(()) => set_state(Link::SignedIn),
        Err(e) => set_state(Link::Failed(e.clone())),
    }
    WAITING.store(false, Ordering::SeqCst);
    result
}

fn sign_in_inner(state: &str, verifier: &str, deadline: Duration) -> Result<(), String> {
    let cfg = config()?;
    let port = redirect_port(&cfg.redirect_uri).ok_or("the redirect_uri has no port")?;
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| format!("port {port} for the sign-in is taken ({e})"))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let accounts = env_or(ACCOUNTS_ENV, ACCOUNTS_URL);
    let url = authorize_url(&accounts, &cfg, &challenge(verifier), state);
    if std::env::var_os(NO_BROWSER_ENV).is_none() {
        crate::netflix::open_in_browser(&url)?;
    }
    let path = redirect_path(&cfg.redirect_uri).to_string();
    let until = Instant::now() + deadline;
    let code = loop {
        if CANCELLED.load(Ordering::SeqCst) {
            return Err("sign-in cancelled".into());
        }
        if Instant::now() >= until {
            return Err("the sign-in was not finished in time".into());
        }
        match listener.accept() {
            Ok((stream, _)) => {
                match answer_browser(stream, &path, state) {
                    Some(Ok(code)) => break code,
                    Some(Err(e)) if e != FOREIGN_ANSWER => return Err(e),
                    _ => {}
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(format!("the sign-in listener failed ({e})")),
        }
    };
    let token_url = format!("{}/api/token", accounts.trim_end_matches('/'));
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("redirect_uri", &cfg.redirect_uri),
        ("client_id", &cfg.client_id),
        ("code_verifier", verifier),
    ]);
    let (_, answer) = post_form(&token_url, &body)?;
    if CANCELLED.load(Ordering::SeqCst) {
        return Err("sign-in cancelled".into());
    }
    let token = parse_token(&answer, now_unix(), None)?;
    save_token(&token)
}

/// Answers one browser request on the redirect address; `None` for a request that is not the
/// redirect (the browser's icon).
fn answer_browser(mut stream: TcpStream, path: &str, state: &str) -> Option<Result<String, String>> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).unwrap_or(0);
    let text = String::from_utf8_lossy(&buf[..n]);
    let first = text.lines().next().unwrap_or("");
    let result = parse_callback(first, path, state);
    let (status, page) = match &result {
        Ok(Some(_)) => ("200 OK", "<h2>playr can now play in the Spotify app</h2><p>You can close this tab and go back to playr.</p>".to_string()),
        Ok(None) => ("404 Not Found", String::new()),
        Err(e) => ("400 Bad Request", format!("<h2>Not signed in</h2><p>{}</p>", e.replace('<', "&lt;"))),
    };
    let html = format!("<!doctype html><meta charset=utf-8><title>playr</title><body style=\"font-family:sans-serif;text-align:center;margin-top:20vh\">{page}");
    let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}", html.len());
    result.transpose()
}

pub fn cancel_sign_in() {
    if WAITING.load(Ordering::SeqCst) {
        CANCELLED.store(true, Ordering::SeqCst);
    }
}

fn devices() -> Result<String, String> {
    let (status, answer) = api_authed("GET", "/v1/me/player/devices", None)?;
    if status != 200 {
        return Err(api_error(status, &answer));
    }
    Ok(answer)
}

/// The Spotify app's player id, starting the app (hidden) when it is not there yet.
fn device(abort: &AtomicBool) -> Result<String, String> {
    let names = host_names();
    if let Some(id) = find_device(&devices()?, &names) {
        return Ok(id);
    }
    app::start()?;
    let until = Instant::now() + APP_START_WAIT;
    while Instant::now() < until {
        if abort.load(Ordering::Relaxed) {
            return Err("stopped".into());
        }
        std::thread::sleep(Duration::from_millis(700));
        if let Some(id) = find_device(&devices()?, &names) {
            return Ok(id);
        }
    }
    Err(format!("the Spotify app did not show up as a player named \"{}\" (is it installed and signed in?)", names[0]))
}

/// Plays a Spotify link in the Spotify app on this computer.
pub fn play(url: &str, abort: &AtomicBool) -> Result<(), String> {
    let body = play_body(url)?;
    let id = device(abort)?;
    let path = format!("/v1/me/player/play?device_id={}", form_escape(&id));
    // A player that just appeared may not take commands for a moment.
    let mut last = String::new();
    for attempt in 0..6 {
        if abort.load(Ordering::Relaxed) {
            return Err("stopped".into());
        }
        let (status, answer) = api_authed("PUT", &path, Some(&body))?;
        match status {
            200..=299 => return Ok(()),
            404 | 502 | 503 => {
                last = api_error(status, &answer);
                if attempt < 5 {
                    std::thread::sleep(Duration::from_millis(800));
                }
            }
            _ => return Err(api_error(status, &answer)),
        }
    }
    Err(last)
}

pub fn control(c: Control) -> Result<(), String> {
    let (method, path) = match c {
        Control::Previous => ("POST", "/v1/me/player/previous"),
        Control::Next => ("POST", "/v1/me/player/next"),
        Control::Pause => ("PUT", "/v1/me/player/pause"),
        Control::Resume => ("PUT", "/v1/me/player/play"),
    };
    let (status, answer) = api_authed(method, path, None)?;
    if (200..300).contains(&status) { Ok(()) } else { Err(api_error(status, &answer)) }
}

/// What the Spotify app plays now: (title — artists, playing), from
/// `GET /v1/me/player/currently-playing`; `None` when nothing is.
pub fn parse_now_playing(answer: &str) -> Option<(String, bool)> {
    let v: Value = serde_json::from_str(answer).ok()?;
    let item = v.get("item")?;
    let title = item.get("name").and_then(Value::as_str)?.to_string();
    let by = item
        .get("artists")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|x| x.get("name").and_then(Value::as_str)).collect::<Vec<_>>().join(", "))
        .filter(|s| !s.is_empty())
        .or_else(|| item.pointer("/show/name").and_then(Value::as_str).map(str::to_string));
    let label = match by {
        Some(by) => format!("{title} — {by}"),
        None => title,
    };
    Some((label, v.get("is_playing").and_then(Value::as_bool).unwrap_or(false)))
}

pub fn now_playing() -> Result<Option<(String, bool)>, String> {
    let (status, answer) = api_authed("GET", "/v1/me/player/currently-playing", None)?;
    match status {
        204 => Ok(None),
        200 => Ok(parse_now_playing(&answer)),
        _ => Err(api_error(status, &answer)),
    }
}

#[cfg(windows)]
mod app {
    use std::process::Command;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible, SW_HIDE, ShowWindow};

    use super::APP_ENV;

    /// How long after starting the app its window is looked for (and hidden again: it may show
    /// itself once more after its splash).
    const HIDE_FOR: Duration = Duration::from_secs(20);

    fn candidates() -> Vec<std::path::PathBuf> {
        let env = |k: &str| std::env::var_os(k).map(std::path::PathBuf::from);
        let mut list = Vec::new();
        if let Some(d) = env("APPDATA") {
            list.push(d.join("Spotify").join("Spotify.exe"));
        }
        if let Some(d) = env("LOCALAPPDATA") {
            list.push(d.join("Microsoft").join("WindowsApps").join("Spotify.exe"));
        }
        list
    }

    pub fn start() -> Result<(), String> {
        match std::env::var(APP_ENV).ok().filter(|s| !s.is_empty()) {
            Some(p) if p == "none" => return Err("the Spotify app is not running".into()),
            Some(p) => {
                Command::new(p).spawn().map_err(|e| format!("cannot start the Spotify app ({e})"))?;
                return Ok(());
            }
            None => {}
        }
        let exe = candidates().into_iter().find(|p| p.exists()).ok_or("the Spotify app is not installed (get it from spotify.com or the Microsoft Store)")?;
        // A Spotify that runs already (signed out, or as another account) gets the start
        // handed to it: its windows are the user's and stay as they are.
        let before = spotify_windows(false);
        Command::new(exe).arg("--minimized").spawn().map_err(|e| format!("cannot start the Spotify app ({e})"))?;
        if before.is_empty() {
            std::thread::spawn(|| {
                let until = Instant::now() + HIDE_FOR;
                while Instant::now() < until {
                    for hwnd in spotify_windows(true) {
                        unsafe { ShowWindow(hwnd as HWND, SW_HIDE) };
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            });
        }
        Ok(())
    }

    fn is_spotify(hwnd: HWND) -> bool {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if pid == 0 {
            return false;
        }
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return false;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) } != 0;
        unsafe { CloseHandle(process) };
        ok && String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase().ends_with("\\spotify.exe")
    }

    struct Found {
        visible_titled_only: bool,
        windows: Vec<isize>,
    }

    unsafe extern "system" fn each(hwnd: HWND, found: LPARAM) -> i32 {
        let found = unsafe { &mut *(found as *mut Found) };
        let wanted = !found.visible_titled_only || unsafe { IsWindowVisible(hwnd) != 0 && GetWindowTextLengthW(hwnd) > 0 };
        if wanted && is_spotify(hwnd) {
            found.windows.push(hwnd as isize);
        }
        1
    }

    /// The Spotify app's top-level windows (only the visible titled ones: those to hide; the
    /// app keeps playing, and starting it again from the Start menu brings its window back).
    fn spotify_windows(visible_titled_only: bool) -> Vec<isize> {
        let mut found = Found { visible_titled_only, windows: Vec::new() };
        unsafe { EnumWindows(Some(each), &mut found as *mut Found as LPARAM) };
        found.windows
    }
}

#[cfg(not(windows))]
mod app {
    use std::process::Command;

    use super::APP_ENV;

    pub fn start() -> Result<(), String> {
        let program = std::env::var(APP_ENV).ok().filter(|s| !s.is_empty());
        let started = match program.as_deref() {
            Some("none") => return Err("the Spotify app is not running".into()),
            Some(p) => Command::new(p).spawn(),
            None if cfg!(target_os = "macos") => Command::new("open").args(["-g", "-a", "Spotify"]).spawn(),
            None => Command::new("spotify").spawn(),
        };
        started.map(|_| ()).map_err(|e| format!("cannot start the Spotify app ({e})"))
    }
}
