//! `playr::spotify_app` ("Native": picks play in the Spotify app, steered through Spotify's Web
//! API): the parsers and builders on their own, and the sign-in, token refresh, choice of the
//! app's player, playing and the player buttons against a local server that stands in for both
//! the Web API and the accounts service. The real Spotify is never contacted.
//!
//! The sign-in lives in statics and in playr's data folder, so every test of it runs its body
//! in a fresh copy of this test binary whose data folder (`LOCALAPPDATA` / `XDG_DATA_HOME`) is
//! a private one, with `PLAYR_SPOTIFY_WEB_API` and `PLAYR_SPOTIFY_ACCOUNTS` pointed at the local
//! server, `COMPUTERNAME` set to [`HOST`] and `PLAYR_SPOTIFY_APP=none` unless a test says
//! otherwise. The child writes what it saw to `result.txt` (as `{:?}`) and the parent compares.

mod common;

use std::fmt::Debug;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::finish;
use playr::spotify_app::{
    self, Config, Control, Link, PREMIUM_NEEDED, Token, api_error, authorize_url, base64url, challenge, form_escape, parse_callback,
    parse_config, parse_now_playing, parse_saved_token, parse_token, pick_device, play_body, redirect_port,
};
use serde_json::json;

const CHILD: &str = "PLAYR_TEST_CHILD";
const DIR: &str = "PLAYR_TEST_DIR";
/// The computer name the child runs under (`COMPUTERNAME`), which the app's player is named by.
const HOST: &str = "PLAYR-TEST-PC";
const CLIENT_ID: &str = "0123456789abcdef0123456789ABCDEF";
const ACCESS: &str = "BQ-access-1";
const FRESH_ACCESS: &str = "BQ-access-2";
/// Characters that need escaping in a form, so a refresh token sent unescaped is caught.
const REFRESH: &str = "AQ/refresh+1=";
const NEW_REFRESH: &str = "AQ-refresh-2";
/// 2100-01-01: a saved token that does not run out during the test.
const FAR: u64 = 4_102_444_800;

const TRACK: &str = "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC";
const ALBUM: &str = "https://open.spotify.com/album/1A2GTWGtFfWp7KSQTwWOyo";
const TRACK_BODY: &str = r#"{"uris":["spotify:track:4uLU6hMCjMI75M1A2tKUQC"]}"#;
const ALBUM_BODY: &str = r#"{"context_uri":"spotify:album:1A2GTWGtFfWp7KSQTwWOyo"}"#;

const DEVICES: &str = "/v1/me/player/devices";
const PLAY: &str = "/v1/me/player/play";
const TOKEN: &str = "/api/token";
const NOW: &str = "/v1/me/player/currently-playing";
/// The app's player id: has a `+`, so an id put into the query unescaped is caught.
const APP_ID: &str = "0d1841b0+976b";
const PLAY_ON_APP: &str = "/v1/me/player/play?device_id=0d1841b0%2B976b";
const NOT_READY: &str = "the Spotify app is not ready to play (no active player)";
const EXPIRED: &str = r#"{"error":{"status":401,"message":"The access token expired"}}"#;

fn shown<T: Debug>(value: T) -> String {
    format!("{value:?}")
}

fn ok() -> Result<(), String> {
    Ok(())
}

fn err(e: &str) -> Result<(), String> {
    Err(e.to_string())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

/// A device list as `GET /v1/me/player/devices` answers it.
fn device_list(devices: serde_json::Value) -> String {
    json!({ "devices": devices }).to_string()
}

fn device(id: &str, name: &str, kind: &str, restricted: bool) -> serde_json::Value {
    json!({ "id": id, "is_active": false, "is_private_session": false, "is_restricted": restricted, "name": name, "type": kind, "volume_percent": 64 })
}

/// A browser player, a phone, a restricted computer and another computer, each named so that
/// only one of the filters turns it down, then the app's player under the host name in lower case.
fn crowded_devices() -> String {
    device_list(json!([
        device("web-0001", "Web Player (Chrome)", "Computer", false),
        device("phone-0002", HOST, "Smartphone", false),
        device("restricted-0003", HOST, "Computer", true),
        device("other-0004", "KITCHEN-PC", "Computer", false),
        device(APP_ID, "playr-test-pc", "Computer", false),
    ]))
}

fn web_player_only() -> String {
    device_list(json!([device("web-0001", "Web Player (Firefox)", "Computer", false)]))
}

fn token_answer(access: &str, refresh: Option<&str>, expires_in: u64) -> String {
    let mut v = json!({ "access_token": access, "token_type": "Bearer", "expires_in": expires_in, "scope": spotify_app::SCOPES });
    if let Some(r) = refresh {
        v["refresh_token"] = json!(r);
    }
    v.to_string()
}

/// A local HTTP server answering every request with what `handler` returns for it and the
/// number of earlier requests to the same route.
mod fake {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[derive(Clone, Debug)]
    pub struct Req {
        pub method: String,
        /// With the query.
        pub path: String,
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    impl Req {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
        }

        pub fn route(&self) -> &str {
            self.path.split('?').next().unwrap_or("")
        }

        pub fn bearer(&self) -> &str {
            self.header("authorization").unwrap_or("")
        }
    }

    type Handler = dyn Fn(&Req, usize) -> (u16, String) + Send + Sync;

    pub struct Server {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        requests: Arc<Mutex<Vec<Req>>>,
    }

    impl Server {
        pub fn start(handler: impl Fn(&Req, usize) -> (u16, String) + Send + Sync + 'static) -> Self {
            let listener = {
                let _ports = super::common::http::PORTS.lock().unwrap_or_else(|p| p.into_inner());
                TcpListener::bind("127.0.0.1:0").expect("bind test server")
            };
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let handler: Arc<Handler> = Arc::new(handler);
            let (thread_stop, thread_requests) = (stop.clone(), requests.clone());
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    if thread_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(conn) = conn else { continue };
                    let (requests, handler) = (thread_requests.clone(), handler.clone());
                    std::thread::spawn(move || serve(conn, &requests, handler.as_ref()));
                }
            });
            Self { addr, stop, requests }
        }

        pub fn base(&self) -> String {
            format!("http://{}", self.addr)
        }

        pub fn requests(&self) -> Vec<Req> {
            self.requests.lock().unwrap().clone()
        }

        /// (method, path with query) of every request, in order.
        pub fn log(&self) -> Vec<(String, String)> {
            self.requests().into_iter().map(|r| (r.method, r.path)).collect()
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(self.addr);
        }
    }

    fn read_request(conn: &TcpStream) -> Option<Req> {
        conn.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        let mut reader = BufReader::new(conn);
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let mut parts = line.split_whitespace();
        let (method, path) = (parts.next()?.to_string(), parts.next()?.to_string());
        let mut headers = Vec::new();
        loop {
            line.clear();
            reader.read_line(&mut line).ok()?;
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            let (n, v) = l.split_once(':')?;
            headers.push((n.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
        let length = headers.iter().find(|(n, _)| n == "content-length").and_then(|(_, v)| v.parse::<usize>().ok()).unwrap_or(0);
        let mut body = vec![0; length];
        reader.read_exact(&mut body).ok()?;
        Some(Req { method, path, headers, body: String::from_utf8_lossy(&body).into_owned() })
    }

    fn serve(mut conn: TcpStream, requests: &Mutex<Vec<Req>>, handler: &Handler) {
        let Some(req) = read_request(&conn) else { return };
        let earlier = {
            let mut log = requests.lock().unwrap();
            let n = log.iter().filter(|r| r.route() == req.route()).count();
            log.push(req.clone());
            n
        };
        let (status, body) = handler(&req, earlier);
        let head = format!("HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        let _ = conn.write_all(head.as_bytes());
        let _ = conn.write_all(body.as_bytes());
        let _ = conn.flush();
    }
}

use fake::Server;

fn get(path: &str) -> (String, String) {
    ("GET".to_string(), path.to_string())
}

fn put(path: &str) -> (String, String) {
    ("PUT".to_string(), path.to_string())
}

fn post(path: &str) -> (String, String) {
    ("POST".to_string(), path.to_string())
}

// ---------------------------------------------------------------------------------------------
// Child processes.

fn is_child() -> bool {
    std::env::var_os(CHILD).is_some()
}

fn test_dir() -> PathBuf {
    PathBuf::from(std::env::var_os(DIR).expect("PLAYR_TEST_DIR"))
}

fn fresh_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("playr-spotify-app").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

fn spotify_dir(dir: &Path) -> PathBuf {
    dir.join("appdata").join("playr").join("spotify")
}

fn config_file(dir: &Path) -> PathBuf {
    spotify_dir(dir).join("web-api.json")
}

fn token_file(dir: &Path) -> PathBuf {
    spotify_dir(dir).join("web-api-token.json")
}

fn write_config(dir: &Path, redirect: &str) {
    std::fs::create_dir_all(spotify_dir(dir)).unwrap();
    std::fs::write(config_file(dir), json!({ "client_id": CLIENT_ID, "redirect_uri": redirect }).to_string()).unwrap();
}

fn write_token(dir: &Path, access: &str, refresh: &str, expires_at: u64) {
    std::fs::create_dir_all(spotify_dir(dir)).unwrap();
    std::fs::write(token_file(dir), json!({ "access_token": access, "refresh_token": refresh, "expires_at": expires_at }).to_string()).unwrap();
}

fn saved_token(dir: &Path) -> Option<Token> {
    parse_saved_token(&std::fs::read_to_string(token_file(dir)).ok()?)
}

/// A data folder with the developer app configured and a token good until [`FAR`].
fn signed_in_dir(name: &str) -> PathBuf {
    let dir = fresh_dir(name);
    write_config(&dir, "http://127.0.0.1:5589/callback");
    write_token(&dir, ACCESS, REFRESH, FAR);
    dir
}

/// A loopback port nobody listens on.
fn free_port() -> u16 {
    let _ports = common::http::PORTS.lock().unwrap_or_else(|p| p.into_inner());
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// In the child: runs `action` and writes its answer for the parent. In the parent: false.
fn child_writes(action: impl FnOnce() -> String) -> bool {
    if !is_child() {
        return false;
    }
    assert_eq!(spotify_app::config_path(), Some(config_file(&test_dir())), "the private data folder is not in effect");
    let result = action();
    std::fs::write(test_dir().join("result.txt"), result).unwrap();
    true
}

/// Runs `test` alone in a copy of this binary with its data folder in `dir` and Spotify at
/// `base`; `env` adds or overrides variables, `remove` takes them away. Returns `result.txt`.
fn run_child_with(test: &str, dir: &Path, base: &str, env: &[(&str, &str)], remove: &[&str]) -> String {
    let data = dir.join("appdata");
    let mut command = Command::new(std::env::current_exe().expect("test binary"));
    command
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env(DIR, dir)
        .env("LOCALAPPDATA", &data)
        .env("XDG_DATA_HOME", &data)
        .env("APPDATA", dir.join("roaming"))
        .env("HOME", dir.join("home"))
        .env("COMPUTERNAME", HOST)
        .env_remove("HOSTNAME")
        .env(spotify_app::API_ENV, base)
        .env(spotify_app::ACCOUNTS_ENV, base)
        .env(spotify_app::APP_ENV, "none")
        .env(spotify_app::NO_BROWSER_ENV, "1");
    for (k, v) in env {
        command.env(k, v);
    }
    for k in remove {
        command.env_remove(k);
    }
    let out = command.output().expect("start the child test");
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{test} failed in the child process:\n{stdout}\n{stderr}");
    assert!(stdout.contains("test result: ok. 1 passed"), "{test} did not run in the child process:\n{stdout}");
    std::fs::read_to_string(dir.join("result.txt")).expect("the child wrote its result")
}

fn run_child(test: &str, dir: &Path, server: &Server, env: &[(&str, &str)]) -> String {
    run_child_with(test, dir, &server.base(), env, &[])
}

fn play_track() -> Result<(), String> {
    spotify_app::play(TRACK, &AtomicBool::new(false))
}

// ---------------------------------------------------------------------------------------------
// Pure functions.

mod config {
    use super::*;

    const REDIRECT: &str = "http://127.0.0.1:5589/callback";
    const BAD_ID: &str = "its client_id is not the 32 letters and digits the developer dashboard shows";
    const BAD_REDIRECT: &str = "its redirect_uri is not a http://127.0.0.1:<port>/… address";

    #[test]
    fn a_32_hex_digit_client_id_and_a_loopback_redirect_are_read_trimmed() {
        let cases = [
            ("as written", json!({ "client_id": CLIENT_ID, "redirect_uri": REDIRECT }).to_string()),
            ("with spaces around both", json!({ "client_id": format!("  {CLIENT_ID}\t"), "redirect_uri": format!(" {REDIRECT} ") }).to_string()),
            ("with other fields", json!({ "name": "playr", "client_id": CLIENT_ID, "redirect_uri": REDIRECT, "secret": 7 }).to_string()),
        ];
        let expected = Ok(Config { client_id: CLIENT_ID.into(), redirect_uri: REDIRECT.into() });
        let mut bad = Vec::new();
        for (case, text) in cases {
            let actual = parse_config(&text);
            expect!(bad, actual == expected, "{case}: parse_config({text}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn a_missing_or_unusable_field_is_named() {
        let with = |id: serde_json::Value, redirect: serde_json::Value| json!({ "client_id": id, "redirect_uri": redirect }).to_string();
        let cases: [(&str, String, &str); 14] = [
            ("no client_id", json!({ "redirect_uri": REDIRECT }).to_string(), "it has no client_id"),
            ("empty client_id", with(json!(""), json!(REDIRECT)), "it has no client_id"),
            ("blank client_id", with(json!("   "), json!(REDIRECT)), "it has no client_id"),
            ("client_id a number", with(json!(1234), json!(REDIRECT)), "it has no client_id"),
            ("client_id of 31 digits", with(json!(&CLIENT_ID[1..]), json!(REDIRECT)), BAD_ID),
            ("client_id of 33 digits", with(json!(format!("{CLIENT_ID}0")), json!(REDIRECT)), BAD_ID),
            ("client_id with a g", with(json!(format!("g{}", &CLIENT_ID[1..])), json!(REDIRECT)), BAD_ID),
            ("no redirect_uri", json!({ "client_id": CLIENT_ID }).to_string(), "it has no redirect_uri"),
            ("blank redirect_uri", with(json!(CLIENT_ID), json!(" ")), "it has no redirect_uri"),
            ("https redirect", with(json!(CLIENT_ID), json!("https://127.0.0.1:5589/callback")), BAD_REDIRECT),
            ("localhost redirect", with(json!(CLIENT_ID), json!("http://localhost:5589/callback")), BAD_REDIRECT),
            ("redirect without a port", with(json!(CLIENT_ID), json!("http://127.0.0.1/callback")), BAD_REDIRECT),
            ("both missing: the client_id is named", json!({}).to_string(), "it has no client_id"),
            ("both unusable: the client_id is named", with(json!("abc"), json!("https://example.com/")), BAD_ID),
        ];
        let mut bad = Vec::new();
        for (case, text, expected) in cases {
            let actual = parse_config(&text);
            expect!(bad, actual == Err(expected.to_string()), "{case}: parse_config({text}) = {actual:?}, expected Err({expected:?})");
        }
        finish(bad);
    }

    #[test]
    fn text_that_is_not_json_says_so_with_the_reason() {
        let actual = parse_config("client_id = 0123");

        // The reason in the brackets is serde_json's own wording.
        assert!(actual.as_ref().is_err_and(|e| e.starts_with("it is not JSON (") && e.ends_with(')') && e.len() > "it is not JSON ()".len()), "{actual:?}");
    }

    #[test]
    fn the_redirect_port_is_the_number_after_127_0_0_1() {
        let cases: [(&str, &str, Option<u16>); 15] = [
            ("with a path", "http://127.0.0.1:5589/callback", Some(5589)),
            ("without a path", "http://127.0.0.1:5590", Some(5590)),
            ("with a query", "http://127.0.0.1:5591?x=1", Some(5591)),
            ("the lowest port", "http://127.0.0.1:1/cb", Some(1)),
            ("the highest port", "http://127.0.0.1:65535/cb", Some(65535)),
            ("port zero", "http://127.0.0.1:0/cb", None),
            ("past the highest port", "http://127.0.0.1:65536/cb", None),
            ("negative port", "http://127.0.0.1:-5/cb", None),
            ("letters for a port", "http://127.0.0.1:abc/cb", None),
            ("empty port", "http://127.0.0.1:/cb", None),
            ("no port", "http://127.0.0.1/cb", None),
            ("https", "https://127.0.0.1:5589/cb", None),
            ("localhost", "http://localhost:5589/cb", None),
            ("another address", "http://127.0.0.2:5589/cb", None),
            ("empty", "", None),
        ];
        let mut bad = Vec::new();
        for (case, uri, expected) in cases {
            let actual = redirect_port(uri);
            expect!(bad, actual == expected, "{case}: redirect_port({uri:?}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }
}

mod pkce {
    use super::*;

    #[test]
    fn base64url_gives_rfc_4648s_test_vectors_without_padding() {
        // RFC 4648 section 10, padding left out (section 3.2 allows that for base64url).
        let cases = [("", ""), ("f", "Zg"), ("fo", "Zm8"), ("foo", "Zm9v"), ("foob", "Zm9vYg"), ("fooba", "Zm9vYmE"), ("foobar", "Zm9vYmFy")];
        let mut bad = Vec::new();
        for (input, expected) in cases {
            let actual = base64url(input.as_bytes());
            expect!(bad, actual == expected, "base64url({input:?}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn base64url_writes_62_and_63_as_dash_and_underscore() {
        // 0xFB 0xFF = 111110 111111 1111(00): 62, 63, 60; 0xFB 0xEF 0xBE = four times 62; 0xFF x3 = four times 63.
        let cases: [(&[u8], &str); 3] = [(&[0xFB, 0xFF], "-_8"), (&[0xFB, 0xEF, 0xBE], "----"), (&[0xFF, 0xFF, 0xFF], "____")];
        let mut bad = Vec::new();
        for (input, expected) in cases {
            let actual = base64url(input);
            expect!(bad, actual == expected, "base64url({input:02X?}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn the_challenge_is_rfc_7636s_s256_of_the_verifier() {
        let cases = [
            ("RFC 7636 appendix B", "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"),
            // SHA-256 of nothing is e3b0c442…b855, base64url-encoded.
            ("empty verifier", "", "47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU"),
        ];
        let mut bad = Vec::new();
        for (case, verifier, expected) in cases {
            let actual = challenge(verifier);
            expect!(bad, actual == expected, "{case}: challenge({verifier:?}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn form_escape_keeps_only_unreserved_characters_and_writes_the_rest_as_upper_case_hex() {
        let cases = [
            ("unreserved", "AZaz09-._~", "AZaz09-._~"),
            ("space", "a b", "a%20b"),
            ("address", "http://127.0.0.1:5589/cb", "http%3A%2F%2F127.0.0.1%3A5589%2Fcb"),
            ("form separators", "&=?+%#", "%26%3D%3F%2B%25%23"),
            ("UTF-8 bytes", "ó€", "%C3%B3%E2%82%AC"),
            ("control characters", "\r\n", "%0D%0A"),
            ("empty", "", ""),
        ];
        let mut bad = Vec::new();
        for (case, input, expected) in cases {
            let actual = form_escape(input);
            expect!(bad, actual == expected, "{case}: form_escape({input:?}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn the_authorize_address_asks_for_a_code_with_the_s256_challenge_the_scopes_and_the_state() {
        let cfg = Config { client_id: CLIENT_ID.into(), redirect_uri: "http://127.0.0.1:5589/callback".into() };

        let actual = authorize_url("http://127.0.0.1:9/accounts/", &cfg, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM", "St4te.~_-x");

        assert_eq!(
            actual,
            "http://127.0.0.1:9/accounts/authorize?client_id=0123456789abcdef0123456789ABCDEF&response_type=code\
             &redirect_uri=http%3A%2F%2F127.0.0.1%3A5589%2Fcallback&code_challenge_method=S256\
             &code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM\
             &scope=user-read-playback-state%20user-modify-playback-state%20user-read-currently-playing&state=St4te.~_-x"
        );
    }

    #[test]
    fn the_scopes_are_reading_and_steering_the_player_and_the_sign_in_waits_five_minutes() {
        assert_eq!(
            (spotify_app::SCOPES, spotify_app::SIGN_IN_DEADLINE),
            ("user-read-playback-state user-modify-playback-state user-read-currently-playing", Duration::from_secs(300))
        );
    }
}

mod callback {
    use super::*;

    const STATE: &str = "S7~state.x";
    const FOREIGN: &str = "the sign-in answer did not belong to this sign-in";

    fn line(target: &str) -> String {
        format!("GET {target} HTTP/1.1")
    }

    #[test]
    fn the_redirect_with_this_sign_ins_state_gives_its_code_unescaped() {
        let cases: [(&str, String, &str); 6] = [
            ("code then state", line("/callback?code=AQB-c0de&state=S7~state.x"), "AQB-c0de"),
            ("state then code", line("/callback?state=S7~state.x&code=AQC-c0de"), "AQC-c0de"),
            ("escaped code and state", line("/callback?code=AQ%2Fx%2By%3D&state=S7%7Estate.x"), "AQ/x+y="),
            ("plus is a space", line("/callback?code=a+b&state=S7~state.x"), "a b"),
            ("a broken escape stays as written", line("/callback?code=a%zz%4&state=S7~state.x"), "a%zz%4"),
            ("other parameters around", line("/callback?iss=x&code=AQD&state=S7~state.x&extra"), "AQD"),
        ];
        let mut bad = Vec::new();
        for (case, request, expected) in cases {
            let actual = parse_callback(&request, "/callback", STATE);
            expect!(bad, actual == Ok(Some(expected.to_string())), "{case}: parse_callback({request:?}) = {actual:?}, expected Ok(Some({expected:?}))");
        }
        finish(bad);
    }

    #[test]
    fn a_request_for_another_path_is_none_to_be_waited_past() {
        let cases: [(&str, String); 6] = [
            ("the browser's icon", line("/favicon.ico")),
            ("below the path", line("/callback/more?code=AQB&state=S7~state.x")),
            ("a longer name", line("/callbacks?code=AQB&state=S7~state.x")),
            ("the root", line("/?code=AQB&state=S7~state.x")),
            ("an empty line", String::new()),
            ("only a method", "GET".to_string()),
        ];
        let mut bad = Vec::new();
        for (case, request) in cases {
            let actual = parse_callback(&request, "/callback", STATE);
            expect!(bad, actual == Ok(None), "{case}: parse_callback({request:?}) = {actual:?}, expected Ok(None)");
        }
        finish(bad);
    }

    #[test]
    fn a_refusal_a_foreign_state_or_a_missing_code_is_an_error() {
        let cases: [(&str, String, &str); 12] = [
            ("declined", line("/callback?error=access_denied&state=S7~state.x"), "the sign-in was declined"),
            ("declined under a foreign state: the state wins", line("/callback?error=access_denied&state=other"), FOREIGN),
            ("another error under a foreign state", line("/callback?error=server_error&state=other"), FOREIGN),
            ("an error without a state", line("/callback?error=access_denied"), FOREIGN),
            ("declined next to a code", line("/callback?code=AQB&error=access_denied&state=S7~state.x"), "the sign-in was declined"),
            ("another error", line("/callback?error=server_error&state=S7~state.x"), "Spotify refused the sign-in (server_error)"),
            ("another error, escaped", line("/callback?error=bad%20thing&state=S7~state.x"), "Spotify refused the sign-in (bad thing)"),
            ("foreign state", line("/callback?code=AQB&state=S7~state.y"), FOREIGN),
            ("state in another case", line("/callback?code=AQB&state=s7~STATE.x"), FOREIGN),
            ("no state", line("/callback?code=AQB"), FOREIGN),
            ("no query", line("/callback"), FOREIGN),
            ("empty code", line("/callback?code=&state=S7~state.x"), "the sign-in answer had no code"),
        ];
        let mut bad = Vec::new();
        for (case, request, expected) in cases {
            let actual = parse_callback(&request, "/callback", STATE);
            expect!(bad, actual == Err(expected.to_string()), "{case}: parse_callback({request:?}) = {actual:?}, expected Err({expected:?})");
        }
        finish(bad);
    }

    #[test]
    fn no_code_at_all_is_an_error_and_of_two_codes_the_first_counts() {
        let missing = parse_callback(&line("/callback?state=S7~state.x"), "/callback", STATE);
        let twice = parse_callback(&line("/callback?code=first&code=second&state=S7~state.x"), "/callback", STATE);

        assert_eq!((missing, twice), (Err("the sign-in answer had no code".to_string()), Ok(Some("first".to_string()))));
    }
}

mod tokens {
    use super::*;

    const AT: u64 = 1_700_000_123;

    fn token(access: &str, refresh: &str, expires_at: u64) -> Token {
        Token { access: access.into(), refresh: refresh.into(), expires_at }
    }

    #[test]
    fn an_answer_gives_the_access_token_a_refresh_token_and_when_it_runs_out() {
        let full = |refresh: serde_json::Value| json!({ "access_token": "BQ-new", "token_type": "Bearer", "expires_in": 1800, "refresh_token": refresh }).to_string();
        let cases: [(&str, String, u64, Option<&str>, Token); 8] = [
            ("code answer", full(json!("AQ-new")), AT, None, token("BQ-new", "AQ-new", AT + 1800)),
            ("a new refresh token replaces the old one", full(json!("AQ-new")), AT, Some("AQ-old"), token("BQ-new", "AQ-new", AT + 1800)),
            ("no refresh token keeps the old one", json!({ "access_token": "BQ-new", "expires_in": 1800 }).to_string(), AT, Some("AQ-old"), token("BQ-new", "AQ-old", AT + 1800)),
            ("an empty refresh token keeps the old one", full(json!("")), AT, Some("AQ-old"), token("BQ-new", "AQ-old", AT + 1800)),
            ("no lifetime is Spotify's hour", json!({ "access_token": "BQ-new", "refresh_token": "AQ-new" }).to_string(), AT, None, token("BQ-new", "AQ-new", AT + 3600)),
            ("a lifetime of zero", json!({ "access_token": "BQ-new", "refresh_token": "AQ-new", "expires_in": 0 }).to_string(), AT, None, token("BQ-new", "AQ-new", AT)),
            ("at the end of time", full(json!("AQ-new")), u64::MAX - 5, None, token("BQ-new", "AQ-new", u64::MAX)),
            ("at time zero", full(json!("AQ-new")), 0, None, token("BQ-new", "AQ-new", 1800)),
        ];
        let mut bad = Vec::new();
        for (case, answer, now, previous, expected) in cases {
            let actual = parse_token(&answer, now, previous);
            expect!(bad, actual == Ok(expected.clone()), "{case}: parse_token({answer}, {now}, {previous:?}) = {actual:?}, expected Ok({expected:?})");
        }
        finish(bad);
    }

    #[test]
    fn a_refusal_or_an_answer_missing_a_token_is_an_error() {
        let cases: [(&str, String, Option<&str>, &str); 8] = [
            (
                "refusal with a description",
                json!({ "error": "invalid_grant", "error_description": "Refresh token revoked" }).to_string(),
                Some("AQ-old"),
                "Spotify refused the sign-in (Refresh token revoked)",
            ),
            ("refusal without a description", json!({ "error": "invalid_client" }).to_string(), Some("AQ-old"), "Spotify refused the sign-in (invalid_client)"),
            (
                "refusal next to tokens",
                json!({ "error": "invalid_grant", "access_token": "BQ-new", "refresh_token": "AQ-new" }).to_string(),
                None,
                "Spotify refused the sign-in (invalid_grant)",
            ),
            ("no access token", json!({ "refresh_token": "AQ-new", "expires_in": 3600 }).to_string(), None, "Spotify's answer had no access token"),
            ("empty access token", json!({ "access_token": "", "refresh_token": "AQ-new" }).to_string(), Some("AQ-old"), "Spotify's answer had no access token"),
            ("no refresh token and none before", json!({ "access_token": "BQ-new", "expires_in": 3600 }).to_string(), None, "Spotify's answer had no refresh token"),
            ("not JSON", "<html>Bad gateway</html>".to_string(), Some("AQ-old"), "Spotify's sign-in service sent an unreadable answer"),
            ("empty", String::new(), None, "Spotify's sign-in service sent an unreadable answer"),
        ];
        let mut bad = Vec::new();
        for (case, answer, previous, expected) in cases {
            let actual = parse_token(&answer, AT, previous);
            expect!(bad, actual == Err(expected.to_string()), "{case}: parse_token({answer}, {AT}, {previous:?}) = {actual:?}, expected Err({expected:?})");
        }
        finish(bad);
    }

    #[test]
    fn a_saved_token_needs_its_refresh_token_and_defaults_the_rest() {
        let cases: [(&str, String, Option<Token>); 8] = [
            ("complete", json!({ "access_token": "BQ-s", "refresh_token": "AQ-s", "expires_at": 1_800_000_001u64 }).to_string(), Some(token("BQ-s", "AQ-s", 1_800_000_001))),
            ("no access token", json!({ "refresh_token": "AQ-s", "expires_at": 1_800_000_002u64 }).to_string(), Some(token("", "AQ-s", 1_800_000_002))),
            ("no expiry", json!({ "access_token": "BQ-s", "refresh_token": "AQ-s" }).to_string(), Some(token("BQ-s", "AQ-s", 0))),
            ("expiry as text", json!({ "access_token": "BQ-s", "refresh_token": "AQ-s", "expires_at": "soon" }).to_string(), Some(token("BQ-s", "AQ-s", 0))),
            ("no refresh token", json!({ "access_token": "BQ-s", "expires_at": 1_800_000_003u64 }).to_string(), None),
            ("empty refresh token", json!({ "access_token": "BQ-s", "refresh_token": "", "expires_at": 1u64 }).to_string(), None),
            ("not JSON", "BQ-s AQ-s".to_string(), None),
            ("empty file", String::new(), None),
        ];
        let mut bad = Vec::new();
        for (case, text, expected) in cases {
            let actual = parse_saved_token(&text);
            expect!(bad, actual == expected, "{case}: parse_saved_token({text}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }
}

mod devices {
    use super::*;

    #[test]
    fn the_apps_player_is_the_unrestricted_computer_named_like_this_one() {
        let cases: [(&str, String, &str, Option<&str>); 8] = [
            ("passing over a web player, a phone, a restricted and another computer", crowded_devices(), HOST, Some(APP_ID)),
            ("exactly named", device_list(json!([device("app-1", HOST, "Computer", false)])), HOST, Some("app-1")),
            ("another case and spaces", device_list(json!([device("app-2", " Playr-Test-Pc ", "computer", false)])), HOST, Some("app-2")),
            ("the host with spaces", device_list(json!([device("app-3", HOST, "COMPUTER", false)])), " PLAYR-TEST-PC ", Some("app-3")),
            (
                "restriction not stated",
                device_list(json!([{ "id": "app-4", "name": HOST, "type": "Computer" }])),
                HOST,
                Some("app-4"),
            ),
            (
                "of two, the first",
                device_list(json!([device("web-1", "Web Player (Edge)", "Computer", false), device("app-5", HOST, "Computer", false), device("app-6", HOST, "Computer", false)])),
                HOST,
                Some("app-5"),
            ),
            ("named like another computer", device_list(json!([device("app-7", "KITCHEN-PC", "Computer", false)])), "KITCHEN-PC", Some("app-7")),
            (
                "a match without an id is passed over",
                device_list(json!([{ "name": HOST, "type": "Computer", "is_restricted": false }, device("app-8", HOST, "Computer", false)])),
                HOST,
                Some("app-8"),
            ),
        ];
        let mut bad = Vec::new();
        for (case, answer, host, expected) in cases {
            let actual = pick_device(&answer, host);
            expect!(bad, actual.as_deref() == expected, "{case}: pick_device(…, {host:?}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn without_such_a_player_there_is_none() {
        let cases: [(&str, String); 9] = [
            ("only a web player", web_player_only()),
            ("a phone named like the computer", device_list(json!([device("phone-1", HOST, "Smartphone", false)]))),
            ("a restricted computer", device_list(json!([device("app-1", HOST, "Computer", true)]))),
            ("another computer", device_list(json!([device("other-1", "KITCHEN-PC", "Computer", false)]))),
            ("a name that only begins like the computer", device_list(json!([device("app-2", "PLAYR-TEST-PC2", "Computer", false)]))),
            ("no devices", device_list(json!([]))),
            ("no device list", json!({ "error": "x" }).to_string()),
            ("devices not a list", json!({ "devices": { "id": "app-3" } }).to_string()),
            ("not JSON", "<html></html>".to_string()),
        ];
        let mut bad = Vec::new();
        for (case, answer) in cases {
            let actual = pick_device(&answer, HOST);
            expect!(bad, actual.is_none(), "{case}: pick_device(…, {HOST:?}) = {actual:?}, expected None");
        }
        finish(bad);
    }

    #[test]
    fn an_empty_or_blank_host_name_matches_no_player_even_one_without_a_name() {
        let unnamed = device_list(json!([device("app-9", "", "Computer", false), device("app-10", "  ", "Computer", false)]));
        let cases = [("empty host", ""), ("blank host", "  ")];
        let mut bad = Vec::new();
        for (case, host) in cases {
            let actual = pick_device(&unnamed, host);
            expect!(bad, actual.is_none(), "{case}: pick_device(…, {host:?}) = {actual:?}, expected None");
        }
        finish(bad);
    }
}

mod bodies {
    use super::*;

    #[test]
    fn a_song_or_episode_plays_alone_and_a_collection_plays_as_its_context() {
        let cases = [
            ("track link", TRACK, TRACK_BODY),
            ("track uri", "spotify:track:4uLU6hMCjMI75M1A2tKUQC", TRACK_BODY),
            ("episode", "https://open.spotify.com/episode/512ojhOuo1ktJprKbVcKyQ", r#"{"uris":["spotify:episode:512ojhOuo1ktJprKbVcKyQ"]}"#),
            ("album with a query", "https://open.spotify.com/album/1A2GTWGtFfWp7KSQTwWOyo?si=abc", ALBUM_BODY),
            ("playlist uri", "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M", r#"{"context_uri":"spotify:playlist:37i9dQZF1DXcBWIGoYBM5M"}"#),
            ("artist under intl", "https://open.spotify.com/intl-pl/artist/0OdUWJ0sBjDrqHygGUXeCF", r#"{"context_uri":"spotify:artist:0OdUWJ0sBjDrqHygGUXeCF"}"#),
            ("show", "https://open.spotify.com/show/2MAi0BvDc6GTFvKFPXnkCL", r#"{"context_uri":"spotify:show:2MAi0BvDc6GTFvKFPXnkCL"}"#),
        ];
        let mut bad = Vec::new();
        for (case, url, expected) in cases {
            let actual = play_body(url);
            expect!(bad, actual == Ok(expected.to_string()), "{case}: play_body({url:?}) = {actual:?}, expected Ok({expected})");
        }
        finish(bad);
    }

    #[test]
    fn anything_but_a_spotify_link_is_refused() {
        let cases = [
            ("another site", "https://example.com/track/4uLU6hMCjMI75M1A2tKUQC"),
            ("an id too short", "spotify:track:4uLU6hMCjMI75M1A2tKUQ"),
            ("an unknown kind", "https://open.spotify.com/user/4uLU6hMCjMI75M1A2tKUQC"),
            ("empty", ""),
        ];
        let mut bad = Vec::new();
        for (case, url) in cases {
            let actual = play_body(url);
            expect!(bad, actual == Err("not a Spotify link".to_string()), "{case}: play_body({url:?}) = {actual:?}, expected Err(\"not a Spotify link\")");
        }
        finish(bad);
    }
}

mod wording {
    use super::*;

    fn refusal(status: u16, message: &str, reason: Option<&str>) -> String {
        let mut error = json!({ "status": status, "message": message });
        if let Some(r) = reason {
            error["reason"] = json!(r);
        }
        json!({ "error": error }).to_string()
    }

    #[test]
    fn a_refusal_is_told_by_its_status_reason_and_message() {
        let cases: [(&str, u16, String, String); 10] = [
            ("premium needed", 403, refusal(403, "Player command failed: Premium required", Some("PREMIUM_REQUIRED")), PREMIUM_NEEDED.into()),
            (
                "403 for another reason",
                403,
                refusal(403, "Player command failed: Restriction violated", Some("UNKNOWN")),
                "Spotify refused it (403: Player command failed: Restriction violated)".into(),
            ),
            ("premium reason under 401", 401, refusal(401, "Premium?", Some("PREMIUM_REQUIRED")), "Spotify refused it (401: Premium?)".into()),
            ("no player", 404, refusal(404, "Player command failed: No active device found", Some("NO_ACTIVE_DEVICE")), NOT_READY.into()),
            ("no player, no body", 404, String::new(), NOT_READY.into()),
            ("too many requests", 429, refusal(429, "API rate limit exceeded", None), "Spotify asks to slow down; try again in a moment".into()),
            ("bad request", 400, refusal(400, "Malformed json", None), "Spotify refused it (400: Malformed json)".into()),
            ("server error without a body", 500, String::new(), "Spotify refused it (500)".into()),
            ("not JSON", 502, "<html>Bad gateway</html>".into(), "Spotify refused it (502)".into()),
            ("empty message", 503, refusal(503, "", None), "Spotify refused it (503)".into()),
        ];
        let mut bad = Vec::new();
        for (case, status, answer, expected) in cases {
            let actual = api_error(status, &answer);
            expect!(bad, actual == expected, "{case}: api_error({status}, {answer}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn premium_needed_says_what_is_missing() {
        assert_eq!(PREMIUM_NEEDED, "Spotify Premium is needed to play in the Spotify app from playr");
    }

    #[test]
    fn now_playing_is_the_title_with_its_artists_or_show_and_whether_it_plays() {
        let artist = |n: &str| json!({ "name": n, "id": "x" });
        type Shown<'a> = Option<(&'a str, bool)>;
        let cases: [(&str, serde_json::Value, Shown); 9] = [
            (
                "a song by two",
                json!({ "is_playing": true, "item": { "name": "Jóga", "artists": [artist("Björk"), artist("Guest Two")] } }),
                Some(("Jóga — Björk, Guest Two", true)),
            ),
            ("a paused episode", json!({ "is_playing": false, "item": { "name": "Ep 7", "show": { "name": "The Show" } } }), Some(("Ep 7 — The Show", false))),
            ("no artists, a show", json!({ "is_playing": true, "item": { "name": "Ep 8", "artists": [], "show": { "name": "Show B" } } }), Some(("Ep 8 — Show B", true))),
            (
                "an artist without a name is left out",
                json!({ "is_playing": true, "item": { "name": "Song C", "artists": [{ "id": "y" }, artist("Third")] } }),
                Some(("Song C — Third", true)),
            ),
            ("neither artists nor show", json!({ "is_playing": true, "item": { "name": "Lone" } }), Some(("Lone", true))),
            ("playing not stated", json!({ "item": { "name": "Song D", "artists": [artist("Fourth")] } }), Some(("Song D — Fourth", false))),
            ("no item (an advert)", json!({ "is_playing": true, "item": null, "currently_playing_type": "ad" }), None),
            ("an item without a name", json!({ "is_playing": true, "item": { "artists": [artist("Fifth")] } }), None),
            ("nothing", json!({}), None),
        ];
        let mut bad = Vec::new();
        for (case, answer, expected) in cases {
            let actual = parse_now_playing(&answer.to_string());
            let expected = expected.map(|(t, p)| (t.to_string(), p));
            expect!(bad, actual == expected, "{case}: parse_now_playing({answer}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn now_playing_of_text_that_is_not_json_is_none() {
        assert_eq!((parse_now_playing(""), parse_now_playing("<html>")), (None, None));
    }
}

// ---------------------------------------------------------------------------------------------
// What the window tells the app when a native job ends.

mod outcome {
    use super::*;
    use playr::ui_spotify::{NativeOutcome, SpotifyBrowser, native_outcome};

    /// (play here, stop here, note, setting changed)
    type Fields = (Option<String>, bool, Option<String>, Option<bool>);

    fn fields(o: NativeOutcome) -> Fields {
        (o.play_here, o.stop_here, o.note, o.native_set)
    }

    #[test]
    fn success_stops_playr_and_a_failure_plays_the_pick_here_saying_why() {
        let cases: [(&str, Result<(), String>, Fields); 3] = [
            ("the app plays", Ok(()), (None, true, Some("Playing in the Spotify app".into()), None)),
            ("premium needed", Err(PREMIUM_NEEDED.into()), (Some(ALBUM.into()), false, Some(format!("Spotify app: {PREMIUM_NEEDED}; playing here instead")), None)),
            (
                "the app is not running",
                Err("the Spotify app is not running".into()),
                (Some(ALBUM.into()), false, Some("Spotify app: the Spotify app is not running; playing here instead".into()), None),
            ),
        ];
        let mut bad = Vec::new();
        for (case, result, expected) in cases {
            let actual = fields(native_outcome(result.clone(), ALBUM));
            expect!(bad, actual == expected, "{case}: native_outcome({result:?}, ALBUM) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn a_window_with_nothing_pending_asks_nothing_of_the_app() {
        let mut browser = SpotifyBrowser::default();

        let actual = fields(browser.poll_native(TRACK));

        assert_eq!(actual, (None, false, None, None));
    }

    const STARTING: &str = "Starting it in the Spotify app…";
    const MOVED_ON: &str = "Not started in the Spotify app: something else plays here now";

    fn starting() -> Fields {
        (None, false, Some(STARTING.into()), None)
    }

    fn played_here() -> Fields {
        (Some(TRACK.into()), false, Some(format!("Spotify app: {PREMIUM_NEEDED}; playing here instead")), None)
    }

    /// Polls with `playing` every 20 ms for `window`, or until an outcome plays the pick here;
    /// returns every outcome that says anything.
    fn poll_for(browser: &mut SpotifyBrowser, playing: &str, window: Duration) -> Vec<Fields> {
        let started = Instant::now();
        let mut said = Vec::new();
        while started.elapsed() < window {
            let o = fields(browser.poll_native(playing));
            if o != (None, false, None, None) {
                let done = o.0.is_some();
                said.push(o);
                if done {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        said
    }

    /// A Web API whose device list takes 500 ms, so a pick is still pending at the first poll,
    /// and which refuses the play request as for an account without Premium.
    fn slow_api() -> Server {
        Server::start(|req, _| match req.route() {
            DEVICES => {
                std::thread::sleep(Duration::from_millis(500));
                (200, crowded_devices())
            }
            _ => (403, r#"{"error":{"status":403,"message":"Premium required","reason":"PREMIUM_REQUIRED"}}"#.into()),
        })
    }

    /// Runs one of the job scenarios below in a child with a sign-in and [`slow_api`];
    /// returns (what the child's polls said, the requests the API saw).
    fn run_job(test: &str, name: &str) -> (String, Vec<(String, String)>) {
        let server = slow_api();
        let dir = signed_in_dir(name);
        let said = run_child(test, &dir, &server, &[]);
        (said, server.log())
    }

    fn browser_with_pick(playing: &str) -> SpotifyBrowser {
        let mut browser = SpotifyBrowser::default();
        browser.play_native(&eframe::egui::Context::default(), TRACK.into(), playing);
        browser
    }

    #[test]
    fn a_pick_that_cannot_play_in_the_app_plays_here_once_it_fails() {
        const TEST: &str = "outcome::a_pick_that_cannot_play_in_the_app_plays_here_once_it_fails";
        if child_writes(|| shown(poll_for(&mut browser_with_pick("a"), "a", Duration::from_secs(5)))) {
            return;
        }

        let (said, log) = run_job(TEST, "job_fails");

        assert_eq!(said, shown(vec![starting(), played_here()]));
        assert_eq!(log, [get(DEVICES), put(PLAY_ON_APP)]);
    }

    #[test]
    fn playrs_stop_emptying_what_plays_does_not_drop_the_pick() {
        const TEST: &str = "outcome::playrs_stop_emptying_what_plays_does_not_drop_the_pick";
        if child_writes(|| shown(poll_for(&mut browser_with_pick("a"), "", Duration::from_secs(5)))) {
            return;
        }

        let (said, log) = run_job(TEST, "job_stop");

        assert_eq!(said, shown(vec![starting(), played_here()]));
        assert_eq!(log, [get(DEVICES), put(PLAY_ON_APP)]);
    }

    #[test]
    fn something_else_playing_here_drops_the_pick_and_says_so() {
        const TEST: &str = "outcome::something_else_playing_here_drops_the_pick_and_says_so";
        if child_writes(|| shown(poll_for(&mut browser_with_pick("a"), "b", Duration::from_millis(1500)))) {
            return;
        }

        let (said, log) = run_job(TEST, "job_moved_on");

        let moved_on: Fields = (None, false, Some(MOVED_ON.into()), None);
        assert_eq!(said, shown(vec![moved_on]), "only the drop is reported, never the job's end");
        assert_eq!(log, [get(DEVICES)], "the dropped job still asked the app to play");
    }

    #[test]
    fn unticking_native_drops_the_pick_and_reports_the_setting() {
        const TEST: &str = "outcome::unticking_native_drops_the_pick_and_reports_the_setting";
        if child_writes(|| {
            let mut browser = browser_with_pick("a");
            let first = fields(browser.poll_native("a"));
            browser.set_native(false);
            let mut said = vec![first];
            said.extend(poll_for(&mut browser, "a", Duration::from_millis(1500)));
            shown((said, browser.native))
        }) {
            return;
        }

        let (said, log) = run_job(TEST, "job_unticked");

        let unticked: Fields = (None, false, None, Some(false));
        assert_eq!(said, shown((vec![starting(), unticked], false)), "(outcomes, native)");
        assert_eq!(log, [get(DEVICES)], "the dropped job still asked the app to play");
    }

    const PAUSE: &str = "/v1/me/player/pause";

    fn played_in_app() -> Fields {
        (None, true, Some("Playing in the Spotify app".into()), None)
    }

    fn paused() -> Fields {
        (None, false, Some(playr::ui_spotify::PAUSED.into()), None)
    }

    /// A Web API on which the pick plays in the app and a pause is taken.
    fn willing_api() -> Server {
        Server::start(|req, _| match req.route() {
            DEVICES => (200, crowded_devices()),
            _ => (204, String::new()),
        })
    }

    /// Picks with `before` playing here, polls with `before` until the app plays, then polls
    /// once with each of `then`; returns every outcome that says anything, after giving a
    /// pause request time to reach the API.
    fn pick_then(before: &str, then: &[&str]) -> String {
        let mut browser = browser_with_pick(before);
        let started = Instant::now();
        let mut said = Vec::new();
        while started.elapsed() < Duration::from_secs(5) {
            let o = fields(browser.poll_native(before));
            if o != (None, false, None, None) {
                let done = o.1;
                said.push(o);
                if done {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        for playing in then {
            let o = fields(browser.poll_native(playing));
            if o != (None, false, None, None) {
                said.push(o);
            }
        }
        std::thread::sleep(Duration::from_millis(700));
        shown(said)
    }

    #[test]
    fn playing_something_else_here_after_the_app_took_over_pauses_the_app() {
        const TEST: &str = "outcome::playing_something_else_here_after_the_app_took_over_pauses_the_app";
        let cases: [(&str, &str, &[&str], bool); 5] = [
            ("another link while playr's stop has not landed yet", "a", &["a", "b", "b"], true),
            ("playr stops, then the user plays a link", "a", &["", "", "b"], true),
            ("playr stops, then the user plays the same thing again", "a", &["", "a"], true),
            ("playr only stops", "a", &["", "", ""], false),
            ("nothing played before, then a link", "", &["", "b"], true),
        ];
        if is_child() {
            let case = std::env::var("PLAYR_TEST_CASE").expect("case");
            let (_, before, then, _) = cases.iter().find(|c| c.0 == case).expect("known case");
            child_writes(|| pick_then(before, then));
            return;
        }
        let mut bad = Vec::new();
        for (i, (case, _, _, pauses)) in cases.iter().enumerate() {
            let server = willing_api();
            let dir = signed_in_dir(&format!("job_pause_{i}"));
            let said = run_child(TEST, &dir, &server, &[("PLAYR_TEST_CASE", case)]);
            let mut expected_said = vec![starting(), played_in_app()];
            let mut expected_log = vec![get(DEVICES), put(PLAY_ON_APP)];
            if *pauses {
                expected_said.push(paused());
                expected_log.push(put(PAUSE));
            }
            expect!(bad, said == shown(&expected_said), "{case}: said {said}, expected {}", shown(&expected_said));
            let log = server.log();
            expect!(bad, log == expected_log, "{case}: the API saw {log:?}, expected {expected_log:?}");
        }
        finish(bad);
    }
}

// ---------------------------------------------------------------------------------------------
// The "Native" setting.

mod setting {
    use super::*;
    use playr::player::Player;
    use playr::resume::{self, ResumeStore};

    fn wait_until_store_is_free(path: &Path) {
        let started = Instant::now();
        while ResumeStore::open(path).is_none() {
            assert!(started.elapsed() < Duration::from_secs(10), "the store stayed locked after the player was dropped");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn the_native_setting_has_its_own_name_and_survives_reopening_apart_from_audio_only() {
        let path = fresh_dir("setting_store").join("resume.redb");
        let store = ResumeStore::open(&path).expect("a fresh store opens");
        let never_set = store.flag(resume::SPOTIFY_NATIVE);
        store.set_flag(resume::SPOTIFY_NATIVE, true);
        store.set_flag(resume::AUDIO_ONLY, false);
        drop(store);

        let store = ResumeStore::open(&path).expect("reopen");

        assert_eq!(resume::SPOTIFY_NATIVE, "spotify_native");
        assert_eq!((never_set, store.flag(resume::SPOTIFY_NATIVE), store.flag(resume::AUDIO_ONLY)), (None, Some(true), Some(false)));
    }

    #[test]
    fn the_players_native_tick_starts_off_and_is_remembered_for_the_next_player() {
        let path = fresh_dir("setting_player").join("resume.redb");
        let start = || Player::with_files(Box::new(|| {}), None, Some(path.clone()));

        let first = start();
        let initially = first.spotify_native();
        first.set_spotify_native(true);
        drop(first);
        wait_until_store_is_free(&path);
        let second = start();
        let carried_on = (second.spotify_native(), second.shared.audio_only());
        second.set_spotify_native(false);
        drop(second);
        wait_until_store_is_free(&path);
        let third = start();
        let carried_off = third.spotify_native();
        drop(third);

        assert_eq!((initially, carried_on, carried_off), (false, (true, false), false));
    }
}

// ---------------------------------------------------------------------------------------------
// The sign-in state, read from the data folder.

mod linked {
    use super::*;

    #[test]
    fn the_state_follows_the_config_and_the_saved_token() {
        const TEST: &str = "linked::the_state_follows_the_config_and_the_saved_token";
        if child_writes(|| shown((spotify_app::state(), spotify_app::signed_in()))) {
            return;
        }
        let no_config = |dir: &Path| format!("Native needs a Spotify developer app: put its client_id and redirect_uri in {}", config_file(dir).display());
        let bad_config = |dir: &Path| {
            format!("{} cannot be used: its client_id is not the 32 letters and digits the developer dashboard shows", config_file(dir).display())
        };
        type Arrange = fn(&Path);
        type Expect = Box<dyn Fn(&Path) -> (Link, bool)>;
        let cases: [(&str, Arrange, Expect); 6] = [
            ("nothing", |_| {}, Box::new(move |d| (Link::NoApp(no_config(d)), false))),
            ("a token without a config", |d| write_token(d, ACCESS, REFRESH, FAR), Box::new(move |d| (Link::NoApp(no_config(d)), false))),
            (
                "a config with a short client id",
                |d| {
                    std::fs::create_dir_all(spotify_dir(d)).unwrap();
                    std::fs::write(config_file(d), json!({ "client_id": "abc123", "redirect_uri": "http://127.0.0.1:5589/cb" }).to_string()).unwrap();
                    write_token(d, ACCESS, REFRESH, FAR);
                },
                Box::new(move |d| (Link::NoApp(bad_config(d)), false)),
            ),
            ("a config without a token", |d| write_config(d, "http://127.0.0.1:5589/cb"), Box::new(|_| (Link::SignedOut, false))),
            (
                "a token without a refresh token",
                |d| {
                    write_config(d, "http://127.0.0.1:5589/cb");
                    std::fs::write(token_file(d), json!({ "access_token": ACCESS, "expires_at": FAR }).to_string()).unwrap();
                },
                Box::new(|_| (Link::SignedOut, false)),
            ),
            (
                "a config and a token",
                |d| {
                    write_config(d, "http://127.0.0.1:5589/cb");
                    write_token(d, ACCESS, REFRESH, FAR);
                },
                Box::new(|_| (Link::SignedIn, true)),
            ),
        ];
        let mut bad = Vec::new();
        for (i, (case, arrange, expected)) in cases.iter().enumerate() {
            let dir = fresh_dir(&format!("state_{i}"));
            arrange(&dir);
            let actual = run_child_with(TEST, &dir, "http://127.0.0.1:9", &[], &[]);
            let expected = shown(expected(&dir));
            expect!(bad, actual == expected, "{case}: (state, signed_in) = {actual}, expected {expected}");
        }
        finish(bad);
    }

    #[test]
    fn an_edited_config_is_read_again() {
        const TEST: &str = "linked::an_edited_config_is_read_again";
        if child_writes(|| {
            let file = config_file(&test_dir());
            // Each rewrite gets a later modification time, so it is a change whatever the clock's grain.
            let rewrite = |client_id: &str, later: u64| {
                std::fs::write(&file, json!({ "client_id": client_id, "redirect_uri": "http://127.0.0.1:5589/cb" }).to_string()).unwrap();
                let at = std::time::SystemTime::now() + Duration::from_secs(later);
                std::fs::File::options().write(true).open(&file).unwrap().set_modified(at).unwrap();
            };
            let first = spotify_app::state();
            rewrite(CLIENT_ID, 10);
            let fixed = spotify_app::state();
            rewrite("abc123", 20);
            let broken = spotify_app::state();
            shown((first, fixed, broken))
        }) {
            return;
        }
        let dir = fresh_dir("config_edited");
        std::fs::create_dir_all(spotify_dir(&dir)).unwrap();
        std::fs::write(config_file(&dir), json!({ "client_id": "abc123", "redirect_uri": "http://127.0.0.1:5589/cb" }).to_string()).unwrap();

        let actual = run_child_with(TEST, &dir, "http://127.0.0.1:9", &[], &[]);

        let bad = Link::NoApp(format!("{} cannot be used: its client_id is not the 32 letters and digits the developer dashboard shows", config_file(&dir).display()));
        assert_eq!(actual, shown((bad.clone(), Link::SignedOut, bad)));
    }

    #[test]
    fn signing_out_deletes_the_saved_token() {
        const TEST: &str = "linked::signing_out_deletes_the_saved_token";
        if child_writes(|| {
            let before = spotify_app::state();
            spotify_app::sign_out();
            shown((before, spotify_app::state(), spotify_app::signed_in(), token_file(&test_dir()).exists()))
        }) {
            return;
        }
        let dir = signed_in_dir("sign_out");

        let actual = run_child_with(TEST, &dir, "http://127.0.0.1:9", &[], &[]);

        assert_eq!(actual, shown((Link::SignedIn, Link::SignedOut, false, false)));
        assert!(!token_file(&dir).exists(), "the token file is still there");
        assert!(config_file(&dir).exists(), "signing out took the developer app's config too");
    }

    #[test]
    fn without_a_sign_in_nothing_is_asked_of_spotify() {
        const TEST: &str = "linked::without_a_sign_in_nothing_is_asked_of_spotify";
        if child_writes(|| shown((play_track(), spotify_app::control(Control::Next), spotify_app::now_playing()))) {
            return;
        }
        let server = Server::start(|_, _| (200, String::new()));
        let dir = fresh_dir("not_signed_in");
        write_config(&dir, "http://127.0.0.1:5589/cb");

        let actual = run_child(TEST, &dir, &server, &[]);

        let refused = "not signed in to Spotify for Native".to_string();
        assert_eq!(actual, shown((Err::<(), _>(refused.clone()), Err::<(), _>(refused.clone()), Err::<Option<(String, bool)>, _>(refused))));
        assert_eq!(server.log(), Vec::<(String, String)>::new());
    }

    #[test]
    fn the_host_name_is_the_computer_name_or_else_the_host_name() {
        const TEST: &str = "linked::the_host_name_is_the_computer_name_or_else_the_host_name";
        if child_writes(spotify_app::host_name) {
            return;
        }
        type Env<'a> = &'a [(&'a str, &'a str)];
        let cases: [(&str, Env, &[&str], &str); 3] = [
            ("both set: the computer name", &[("HOSTNAME", "lin-box")], &[], HOST),
            ("only HOSTNAME", &[("HOSTNAME", "lin-box")], &["COMPUTERNAME"], "lin-box"),
            ("neither", &[], &["COMPUTERNAME", "HOSTNAME"], ""),
        ];
        let mut bad = Vec::new();
        for (i, (case, env, remove, expected)) in cases.into_iter().enumerate() {
            let dir = fresh_dir(&format!("host_{i}"));
            let actual = run_child_with(TEST, &dir, "http://127.0.0.1:9", env, remove);
            expect!(bad, actual == expected, "{case}: host_name() = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }
}

// ---------------------------------------------------------------------------------------------
// Playing in the app.

mod playing {
    use super::*;

    #[test]
    fn a_song_and_an_album_go_to_the_apps_player_with_their_own_bodies() {
        const TEST: &str = "playing::a_song_and_an_album_go_to_the_apps_player_with_their_own_bodies";
        if child_writes(|| shown((play_track(), spotify_app::play(ALBUM, &AtomicBool::new(false))))) {
            return;
        }
        let server = Server::start(|req, _| match req.route() {
            DEVICES => (200, crowded_devices()),
            PLAY => (204, String::new()),
            _ => (404, String::new()),
        });
        let dir = signed_in_dir("bodies");

        let actual = run_child(TEST, &dir, &server, &[]);

        let requests = server.requests();
        let puts: Vec<(&str, Option<&str>)> = requests.iter().filter(|r| r.method == "PUT").map(|r| (r.body.as_str(), r.header("content-type"))).collect();
        let bearers: Vec<&str> = requests.iter().map(|r| r.bearer()).collect();
        assert_eq!(actual, shown((ok(), ok())));
        assert_eq!(server.log(), [get(DEVICES), put(PLAY_ON_APP), get(DEVICES), put(PLAY_ON_APP)]);
        assert_eq!(puts, [(TRACK_BODY, Some("application/json")), (ALBUM_BODY, Some("application/json"))]);
        assert_eq!(bearers, ["Bearer BQ-access-1"; 4]);
    }

    #[test]
    fn a_link_that_is_not_spotifys_is_refused_before_asking_spotify() {
        const TEST: &str = "playing::a_link_that_is_not_spotifys_is_refused_before_asking_spotify";
        if child_writes(|| shown(spotify_app::play("https://example.com/track/4uLU6hMCjMI75M1A2tKUQC", &AtomicBool::new(false)))) {
            return;
        }
        let server = Server::start(|_, _| (200, crowded_devices()));
        let dir = signed_in_dir("not_a_link");

        let actual = run_child(TEST, &dir, &server, &[]);

        assert_eq!((actual, server.log()), (shown(err("not a Spotify link")), vec![]));
    }

    #[test]
    fn a_player_not_ready_yet_is_asked_again_after_404_502_and_503() {
        const TEST: &str = "playing::a_player_not_ready_yet_is_asked_again_after_404_502_and_503";
        if child_writes(|| {
            let started = Instant::now();
            let result = play_track();
            shown((result, started.elapsed() >= Duration::from_millis(3 * 800)))
        }) {
            return;
        }
        let server = Server::start(|req, earlier| match (req.route(), earlier) {
            (DEVICES, _) => (200, crowded_devices()),
            (PLAY, 0) => (404, r#"{"error":{"status":404,"message":"Device not found"}}"#.into()),
            (PLAY, 1) => (502, String::new()),
            (PLAY, 2) => (503, String::new()),
            (PLAY, _) => (204, String::new()),
            _ => (404, String::new()),
        });
        let dir = signed_in_dir("retry");

        let actual = run_child(TEST, &dir, &server, &[]);

        assert_eq!(actual, shown((ok(), true)), "(result, waited 0.8 s between the tries)");
        assert_eq!(server.log(), [get(DEVICES), put(PLAY_ON_APP), put(PLAY_ON_APP), put(PLAY_ON_APP), put(PLAY_ON_APP)]);
    }

    #[test]
    fn a_player_that_stays_not_ready_is_given_up_after_six_tries() {
        const TEST: &str = "playing::a_player_that_stays_not_ready_is_given_up_after_six_tries";
        if child_writes(|| {
            let started = Instant::now();
            let result = play_track();
            let took = started.elapsed();
            // Five pauses of 0.8 s between six tries, none after the last.
            shown((result, took >= Duration::from_millis(4000) && took < Duration::from_millis(4600), took.as_millis()))
        }) {
            return;
        }
        let server = Server::start(|req, _| match req.route() {
            DEVICES => (200, crowded_devices()),
            _ => (404, r#"{"error":{"status":404,"message":"Device not found"}}"#.into()),
        });
        let dir = signed_in_dir("give_up");

        let actual = run_child(TEST, &dir, &server, &[]);

        let mut expected_log = vec![get(DEVICES)];
        expected_log.extend(std::iter::repeat_n(put(PLAY_ON_APP), 6));
        let (shown_result, timing) = actual.rsplit_once(", ").expect("(result, in time, ms)");
        assert_eq!((shown_result, server.log()), (format!("({:?}, true", err(NOT_READY)).as_str(), expected_log), "took {} ms", timing.trim_end_matches(')'));
    }

    #[test]
    fn any_other_refusal_of_play_fails_at_once() {
        const TEST: &str = "playing::any_other_refusal_of_play_fails_at_once";
        if child_writes(|| shown(play_track())) {
            return;
        }
        let cases: [(&str, u16, &str, &str); 5] = [
            ("premium needed", 403, r#"{"error":{"status":403,"message":"Player command failed: Premium required","reason":"PREMIUM_REQUIRED"}}"#, PREMIUM_NEEDED),
            (
                "restricted",
                403,
                r#"{"error":{"status":403,"message":"Player command failed: Restriction violated","reason":"UNKNOWN"}}"#,
                "Spotify refused it (403: Player command failed: Restriction violated)",
            ),
            ("too many requests", 429, r#"{"error":{"status":429,"message":"API rate limit exceeded"}}"#, "Spotify asks to slow down; try again in a moment"),
            ("bad request", 400, r#"{"error":{"status":400,"message":"Malformed json"}}"#, "Spotify refused it (400: Malformed json)"),
            ("server error", 500, "", "Spotify refused it (500)"),
        ];
        let mut bad = Vec::new();
        for (i, (case, status, body, expected)) in cases.into_iter().enumerate() {
            let server = Server::start(move |req, _| match req.route() {
                DEVICES => (200, crowded_devices()),
                _ => (status, body.to_string()),
            });
            let dir = signed_in_dir(&format!("refused_{i}"));
            let actual = run_child(TEST, &dir, &server, &[]);
            let log = server.log();
            expect!(bad, actual == shown(err(expected)), "{case}: play = {actual}, expected {:?}", err(expected));
            expect!(bad, log == [get(DEVICES), put(PLAY_ON_APP)], "{case}: requests {log:?}, expected one device list and one play");
        }
        finish(bad);
    }

    #[test]
    fn a_refused_device_list_stops_before_playing() {
        const TEST: &str = "playing::a_refused_device_list_stops_before_playing";
        if child_writes(|| shown(play_track())) {
            return;
        }
        let cases: [(&str, u16, &str, &str); 2] = [
            ("premium needed", 403, r#"{"error":{"status":403,"message":"Premium required","reason":"PREMIUM_REQUIRED"}}"#, PREMIUM_NEEDED),
            ("server error", 500, r#"{"error":{"status":500,"message":"Server error"}}"#, "Spotify refused it (500: Server error)"),
        ];
        let mut bad = Vec::new();
        for (i, (case, status, body, expected)) in cases.into_iter().enumerate() {
            let server = Server::start(move |_, _| (status, body.to_string()));
            let dir = signed_in_dir(&format!("devices_refused_{i}"));
            let actual = run_child(TEST, &dir, &server, &[]);
            let log = server.log();
            expect!(bad, actual == shown(err(expected)), "{case}: play = {actual}, expected {:?}", err(expected));
            expect!(bad, log == [get(DEVICES)], "{case}: requests {log:?}, expected only the device list");
        }
        finish(bad);
    }

    #[test]
    fn without_the_apps_player_and_no_app_to_start_it_fails_without_playing_in_a_web_player() {
        const TEST: &str = "playing::without_the_apps_player_and_no_app_to_start_it_fails_without_playing_in_a_web_player";
        if child_writes(|| shown(play_track())) {
            return;
        }
        let server = Server::start(|req, _| match req.route() {
            DEVICES => (200, web_player_only()),
            _ => (204, String::new()),
        });
        let dir = signed_in_dir("no_app");

        let actual = run_child(TEST, &dir, &server, &[]);

        assert_eq!((actual, server.log()), (shown(err("the Spotify app is not running")), vec![get(DEVICES)]));
    }

    #[test]
    fn an_abort_before_the_play_request_sends_none() {
        const TEST: &str = "playing::an_abort_before_the_play_request_sends_none";
        if child_writes(|| shown(spotify_app::play(TRACK, &AtomicBool::new(true)))) {
            return;
        }
        let server = Server::start(|req, _| match req.route() {
            DEVICES => (200, crowded_devices()),
            _ => (204, String::new()),
        });
        let dir = signed_in_dir("abort_early");

        let actual = run_child(TEST, &dir, &server, &[]);

        assert_eq!((actual, server.log()), (shown(err("stopped")), vec![get(DEVICES)]));
    }

    /// This machine's full (DNS) host name, which `COMPUTERNAME` shortens to 15 characters.
    #[cfg(windows)]
    fn dns_host_name() -> String {
        use windows_sys::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        let ok = unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut len) } != 0;
        assert!(ok && len > 0, "GetComputerNameExW gave no DNS host name");
        String::from_utf16_lossy(&buf[..len as usize])
    }

    #[cfg(windows)]
    #[test]
    fn a_15_character_computer_name_also_looks_for_the_player_under_the_dns_host_name() {
        const TEST: &str = "playing::a_15_character_computer_name_also_looks_for_the_player_under_the_dns_host_name";
        const CUT: &str = "PLAYR-TEST-PC15";
        if child_writes(|| shown(play_track())) {
            return;
        }
        let dns = dns_host_name();
        assert!(!dns.eq_ignore_ascii_case(CUT), "the machine's DNS name is the test's computer name");
        let other = device("other-0004", "KITCHEN-PC", "Computer", false);
        let by_dns = device("dns-0005", &dns, "Computer", false);
        let by_cut = device("cut-0006", CUT, "Computer", false);
        // (case, devices, the id played on)
        let cases = [
            ("only the DNS name matches", device_list(json!([other.clone(), by_dns.clone()])), "dns-0005"),
            ("both match: the computer name first", device_list(json!([other, by_dns, by_cut])), "cut-0006"),
        ];
        let mut bad = Vec::new();
        for (i, (case, devices, id)) in cases.into_iter().enumerate() {
            let server = Server::start(move |req, _| match req.route() {
                DEVICES => (200, devices.clone()),
                _ => (204, String::new()),
            });
            let dir = signed_in_dir(&format!("dns_name_{i}"));
            let actual = run_child(TEST, &dir, &server, &[("COMPUTERNAME", CUT)]);
            let log = server.log();
            let wanted = [get(DEVICES), put(&format!("{PLAY}?device_id={id}"))];
            expect!(bad, actual == shown(ok()), "{case}: play = {actual}");
            expect!(bad, log == wanted, "{case}: requests {log:?}, expected {wanted:?}");
        }
        finish(bad);
    }

    #[cfg(windows)]
    #[test]
    fn a_shorter_computer_name_does_not_try_the_dns_host_name() {
        const TEST: &str = "playing::a_shorter_computer_name_does_not_try_the_dns_host_name";
        if child_writes(|| shown(play_track())) {
            return;
        }
        let devices = device_list(json!([device("dns-0005", &dns_host_name(), "Computer", false)]));
        let server = Server::start(move |req, _| match req.route() {
            DEVICES => (200, devices.clone()),
            _ => (204, String::new()),
        });
        let dir = signed_in_dir("dns_name_short");

        let actual = run_child(TEST, &dir, &server, &[("COMPUTERNAME", "PLAYR-TEST-P14")]);

        assert_eq!((actual, server.log()), (shown(err("the Spotify app is not running")), vec![get(DEVICES)]));
    }

    /// A batch file standing in for the Spotify app: it leaves `started.txt` next to itself.
    #[cfg(windows)]
    fn fake_app(dir: &Path) -> (PathBuf, PathBuf) {
        let app = dir.join("fake-spotify.bat");
        std::fs::write(&app, "@echo off\r\necho started>\"%~dp0started.txt\"\r\n").unwrap();
        (app, dir.join("started.txt"))
    }

    #[cfg(windows)]
    #[test]
    fn a_missing_player_starts_the_app_and_plays_once_its_player_shows_up() {
        const TEST: &str = "playing::a_missing_player_starts_the_app_and_plays_once_its_player_shows_up";
        if child_writes(|| shown(play_track())) {
            return;
        }
        let dir = signed_in_dir("start_app");
        let (app, started) = fake_app(&dir);
        let marker = started.clone();
        let server = Server::start(move |req, _| match req.route() {
            DEVICES if marker.exists() => (200, crowded_devices()),
            DEVICES => (200, web_player_only()),
            _ => (204, String::new()),
        });

        let actual = run_child(TEST, &dir, &server, &[(spotify_app::APP_ENV, app.to_str().unwrap())]);

        let log = server.log();
        let device_lists = log.iter().filter(|r| **r == get(DEVICES)).count();
        assert_eq!(actual, shown(ok()));
        assert!(started.exists(), "the app was not started");
        assert!(device_lists >= 2, "the device list was not asked again after starting the app: {log:?}");
        assert_eq!(log.len(), device_lists + 1, "{log:?}");
        assert_eq!((log.first(), log.last()), (Some(&get(DEVICES)), Some(&put(PLAY_ON_APP))));
    }

    #[test]
    fn an_app_that_cannot_be_started_says_so() {
        const TEST: &str = "playing::an_app_that_cannot_be_started_says_so";
        if child_writes(|| shown(play_track())) {
            return;
        }
        let server = Server::start(|_, _| (200, web_player_only()));
        let dir = signed_in_dir("start_fails");
        let missing = dir.join("no-such-spotify.exe");

        let actual = run_child(TEST, &dir, &server, &[(spotify_app::APP_ENV, missing.to_str().unwrap())]);

        // The bracket holds the operating system's words for the missing file.
        let prefix = "Err(\"cannot start the Spotify app (";
        assert!(actual.starts_with(prefix) && actual.ends_with(")\")") && actual.len() > prefix.len() + 3, "{actual}");
        assert_eq!(server.log(), [get(DEVICES)]);
    }

    #[cfg(windows)]
    #[test]
    fn waiting_for_the_started_app_ends_on_abort() {
        const TEST: &str = "playing::waiting_for_the_started_app_ends_on_abort";
        if child_writes(|| {
            let abort = Arc::new(AtomicBool::new(false));
            let later = abort.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1500));
                later.store(true, Ordering::Relaxed);
            });
            let started = Instant::now();
            let result = spotify_app::play(TRACK, &abort);
            shown((result, started.elapsed() < Duration::from_secs(5)))
        }) {
            return;
        }
        let dir = signed_in_dir("abort_waiting");
        let (app, _) = fake_app(&dir);
        let server = Server::start(|_, _| (200, web_player_only()));

        let actual = run_child(TEST, &dir, &server, &[(spotify_app::APP_ENV, app.to_str().unwrap())]);

        let log = server.log();
        assert_eq!(actual, shown((err("stopped"), true)), "(result, ended within 5 s)");
        assert!(log.len() >= 2 && log.iter().all(|r| *r == get(DEVICES)), "{log:?}");
    }

    #[cfg(windows)]
    #[test]
    fn an_app_whose_player_never_shows_up_is_given_up_after_25_seconds() {
        const TEST: &str = "playing::an_app_whose_player_never_shows_up_is_given_up_after_25_seconds";
        if child_writes(|| {
            let started = Instant::now();
            let result = play_track();
            let waited = started.elapsed();
            shown((result, waited >= Duration::from_secs(25) && waited < Duration::from_secs(32)))
        }) {
            return;
        }
        let dir = signed_in_dir("never_shows");
        let (app, _) = fake_app(&dir);
        let server = Server::start(|_, _| (200, web_player_only()));

        let actual = run_child(TEST, &dir, &server, &[(spotify_app::APP_ENV, app.to_str().unwrap())]);

        let expected = format!("the Spotify app did not show up as a player named \"{HOST}\" (is it installed and signed in?)");
        assert_eq!(actual, shown((err(&expected), true)), "(result, gave up after 25 s)");
        assert!(server.log().iter().all(|r| *r == get(DEVICES)), "{:?}", server.log());
    }
}

// ---------------------------------------------------------------------------------------------
// The access token.

mod refreshing {
    use super::*;

    /// The refresh request playr must send for [`REFRESH`].
    const REFRESH_FORM: &str = "grant_type=refresh_token&refresh_token=AQ%2Frefresh%2B1%3D&client_id=0123456789abcdef0123456789ABCDEF";

    #[test]
    fn a_turned_down_access_token_is_refreshed_once_and_the_request_repeated_keeping_the_refresh_token() {
        const TEST: &str = "refreshing::a_turned_down_access_token_is_refreshed_once_and_the_request_repeated_keeping_the_refresh_token";
        if child_writes(|| shown(play_track())) {
            return;
        }
        let server = Server::start(|req, _| match req.route() {
            TOKEN => (200, token_answer(FRESH_ACCESS, None, 1800)),
            _ if req.bearer() != "Bearer BQ-access-2" => (401, EXPIRED.into()),
            DEVICES => (200, crowded_devices()),
            _ => (204, String::new()),
        });
        let dir = signed_in_dir("refresh_on_401");

        let before = unix_now();
        let actual = run_child(TEST, &dir, &server, &[]);
        let after = unix_now();

        let requests = server.requests();
        let bearers: Vec<&str> = requests.iter().map(|r| r.bearer()).collect();
        let token = saved_token(&dir).expect("a saved token");
        assert_eq!(actual, shown(ok()));
        assert_eq!(server.log(), [get(DEVICES), post(TOKEN), get(DEVICES), put(PLAY_ON_APP)]);
        assert_eq!(bearers, ["Bearer BQ-access-1", "", "Bearer BQ-access-2", "Bearer BQ-access-2"]);
        assert_eq!((requests[1].body.as_str(), requests[1].header("content-type")), (REFRESH_FORM, Some("application/x-www-form-urlencoded")));
        assert_eq!((token.access.as_str(), token.refresh.as_str()), (FRESH_ACCESS, REFRESH));
        assert!((before + 1800..=after + 1800).contains(&token.expires_at), "expires_at {} not 1800 s after the refresh ({before}..={after})", token.expires_at);
    }

    #[test]
    fn a_second_refusal_after_the_refresh_is_reported_without_refreshing_again() {
        const TEST: &str = "refreshing::a_second_refusal_after_the_refresh_is_reported_without_refreshing_again";
        if child_writes(|| shown(play_track())) {
            return;
        }
        let server = Server::start(|req, _| match req.route() {
            TOKEN => (200, token_answer(FRESH_ACCESS, None, 3600)),
            _ => (401, EXPIRED.into()),
        });
        let dir = signed_in_dir("refused_twice");

        let actual = run_child(TEST, &dir, &server, &[]);

        assert_eq!(actual, shown(err("Spotify refused it (401: The access token expired)")));
        assert_eq!(server.log(), [get(DEVICES), post(TOKEN), get(DEVICES)]);
    }

    #[test]
    fn a_token_running_out_within_a_minute_or_without_an_access_token_is_refreshed_first() {
        const TEST: &str = "refreshing::a_token_running_out_within_a_minute_or_without_an_access_token_is_refreshed_first";
        if child_writes(|| shown(play_track())) {
            return;
        }
        let now = unix_now();
        // (case, saved access, saved expiry, refreshed first)
        let cases: [(&str, &str, u64, bool); 5] = [
            ("long expired", ACCESS, 1, true),
            ("expired a second ago", ACCESS, now - 1, true),
            ("running out in 30 s", ACCESS, now + 30, true),
            ("no access token", "", FAR, true),
            ("good for ten more minutes", ACCESS, now + 600, false),
        ];
        let mut bad = Vec::new();
        for (i, (case, access, expires_at, refreshed)) in cases.into_iter().enumerate() {
            let server = Server::start(|req, _| match req.route() {
                TOKEN => (200, token_answer(FRESH_ACCESS, Some(NEW_REFRESH), 3600)),
                DEVICES => (200, crowded_devices()),
                _ => (204, String::new()),
            });
            let dir = fresh_dir(&format!("refresh_first_{i}"));
            write_config(&dir, "http://127.0.0.1:5589/cb");
            write_token(&dir, access, REFRESH, expires_at);
            let actual = run_child(TEST, &dir, &server, &[]);
            let requests = server.requests();
            let api_bearers: Vec<&str> = requests.iter().filter(|r| r.route() != TOKEN).map(|r| r.bearer()).collect();
            let token = saved_token(&dir).map(|t| (t.access, t.refresh));
            let (log, bearer, kept) = if refreshed {
                (vec![post(TOKEN), get(DEVICES), put(PLAY_ON_APP)], "Bearer BQ-access-2", (FRESH_ACCESS.to_string(), NEW_REFRESH.to_string()))
            } else {
                (vec![get(DEVICES), put(PLAY_ON_APP)], "Bearer BQ-access-1", (ACCESS.to_string(), REFRESH.to_string()))
            };
            expect!(bad, actual == shown(ok()), "{case}: play = {actual}");
            expect!(bad, server.log() == log, "{case}: requests {:?}, expected {log:?}", server.log());
            expect!(bad, api_bearers == [bearer; 2], "{case}: sent {api_bearers:?}, expected {bearer:?} twice");
            expect!(bad, token == Some(kept.clone()), "{case}: saved {token:?}, expected {kept:?}");
        }
        finish(bad);
    }

    #[test]
    fn a_refresh_token_spotify_turns_down_is_forgotten_and_asks_to_sign_in_again() {
        const TEST: &str = "refreshing::a_refresh_token_spotify_turns_down_is_forgotten_and_asks_to_sign_in_again";
        if child_writes(|| shown((play_track(), spotify_app::state()))) {
            return;
        }
        let cases: [(&str, u16, String, &str); 2] = [
            ("revoked", 400, json!({ "error": "invalid_grant", "error_description": "Refresh token revoked" }).to_string(), "Spotify refused the sign-in (Refresh token revoked); sign in again"),
            ("unknown client", 401, json!({ "error": "invalid_client", "error_description": "Invalid client" }).to_string(), "Spotify refused the sign-in (Invalid client); sign in again"),
        ];
        let mut bad = Vec::new();
        for (i, (case, status, body, expected)) in cases.into_iter().enumerate() {
            let server = Server::start(move |_, _| (status, body.clone()));
            let dir = fresh_dir(&format!("refresh_refused_{i}"));
            write_config(&dir, "http://127.0.0.1:5589/cb");
            write_token(&dir, ACCESS, REFRESH, 1);
            let actual = run_child(TEST, &dir, &server, &[]);
            let wanted = shown((err(expected), Link::Failed(expected.to_string())));
            expect!(bad, actual == wanted, "{case}: (play, state) = {actual}, expected {wanted}");
            expect!(bad, !token_file(&dir).exists(), "{case}: the token file was kept");
            expect!(bad, server.log() == [post(TOKEN)], "{case}: requests {:?}", server.log());
        }
        finish(bad);
    }

    #[test]
    fn an_unreadable_refresh_answer_keeps_the_sign_in() {
        const TEST: &str = "refreshing::an_unreadable_refresh_answer_keeps_the_sign_in";
        if child_writes(|| shown((play_track(), spotify_app::state()))) {
            return;
        }
        let server = Server::start(|_, _| (503, "<html>Service unavailable</html>".into()));
        let dir = fresh_dir("refresh_unreadable");
        write_config(&dir, "http://127.0.0.1:5589/cb");
        write_token(&dir, ACCESS, REFRESH, 1);

        let actual = run_child(TEST, &dir, &server, &[]);

        assert_eq!(actual, shown((err("Spotify's sign-in service sent an unreadable answer"), Link::SignedIn)));
        assert_eq!(saved_token(&dir), Some(Token { access: ACCESS.into(), refresh: REFRESH.into(), expires_at: 1 }));
        assert_eq!(server.log(), [post(TOKEN)]);
    }
}

// ---------------------------------------------------------------------------------------------
// The player buttons and what plays.

mod controls {
    use super::*;

    const ALL: [Control; 4] = [Control::Previous, Control::Pause, Control::Resume, Control::Next];

    #[test]
    fn each_button_is_its_own_request_to_the_player() {
        const TEST: &str = "controls::each_button_is_its_own_request_to_the_player";
        if child_writes(|| shown(ALL.map(spotify_app::control))) {
            return;
        }
        let server = Server::start(|_, _| (204, String::new()));
        let dir = signed_in_dir("controls");

        let actual = run_child(TEST, &dir, &server, &[]);

        let requests = server.requests();
        let sent: Vec<(&str, &str)> = requests.iter().map(|r| (r.bearer(), r.body.as_str())).collect();
        assert_eq!(actual, shown([ok(), ok(), ok(), ok()]));
        assert_eq!(server.log(), [post("/v1/me/player/previous"), put("/v1/me/player/pause"), put(PLAY), post("/v1/me/player/next")]);
        assert_eq!(sent, [("Bearer BQ-access-1", ""); 4]);
    }

    #[test]
    fn a_refused_button_says_why() {
        const TEST: &str = "controls::a_refused_button_says_why";
        if child_writes(|| shown(ALL.map(spotify_app::control))) {
            return;
        }
        let server = Server::start(|req, _| match req.route() {
            "/v1/me/player/previous" => (404, String::new()),
            "/v1/me/player/pause" => (403, r#"{"error":{"status":403,"message":"Premium required","reason":"PREMIUM_REQUIRED"}}"#.into()),
            PLAY => (429, String::new()),
            _ => (500, r#"{"error":{"status":500,"message":"Server error"}}"#.into()),
        });
        let dir = signed_in_dir("controls_refused");

        let actual = run_child(TEST, &dir, &server, &[]);

        assert_eq!(
            actual,
            shown([err(NOT_READY), err(PREMIUM_NEEDED), err("Spotify asks to slow down; try again in a moment"), err("Spotify refused it (500: Server error)")])
        );
    }

    #[test]
    fn now_playing_is_none_on_204_read_on_200_and_an_error_otherwise() {
        const TEST: &str = "controls::now_playing_is_none_on_204_read_on_200_and_an_error_otherwise";
        if child_writes(|| shown([spotify_app::now_playing(), spotify_app::now_playing(), spotify_app::now_playing(), spotify_app::now_playing()])) {
            return;
        }
        let server = Server::start(|_, earlier| match earlier {
            0 => (204, String::new()),
            1 => (200, json!({ "is_playing": true, "item": { "name": "Jóga", "artists": [{ "name": "Björk" }] } }).to_string()),
            2 => (200, "{}".into()),
            _ => (500, r#"{"error":{"status":500,"message":"Server error"}}"#.into()),
        });
        let dir = signed_in_dir("now_playing");

        let actual = run_child(TEST, &dir, &server, &[]);

        let expected: [Result<Option<(String, bool)>, String>; 4] =
            [Ok(None), Ok(Some(("Jóga — Björk".into(), true))), Ok(None), Err("Spotify refused it (500: Server error)".into())];
        assert_eq!(actual, shown(expected));
        assert_eq!(server.log(), vec![get(NOW); 4]);
    }
}

// ---------------------------------------------------------------------------------------------
// The browser sign-in. `sign_in` picks a random state and verifier; `sign_in_with` takes them,
// so a test can answer as Spotify's redirect would. The authorize address is never shown (the
// browser is not opened), so the challenge sent to Spotify cannot be observed here.

mod sign_in {
    use super::*;

    const STATE: &str = "St4te-~._x";
    /// [`STATE`] as a browser's redirect carries it, escaped.
    const STATE_IN_URL: &str = "St4te-%7E._x";
    /// RFC 7636 appendix B's verifier.
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const FOREIGN: &str = "the sign-in answer did not belong to this sign-in";

    /// The whole page the listener sends with `body` in it.
    fn page(body: &str) -> String {
        format!("<!doctype html><meta charset=utf-8><title>playr</title><body style=\"font-family:sans-serif;text-align:center;margin-top:20vh\">{body}")
    }

    fn refused_page(reason: &str) -> (String, String) {
        ("HTTP/1.1 400 Bad Request".to_string(), page(&format!("<h2>Not signed in</h2><p>{reason}</p>")))
    }

    /// Starts `sign_in_with(STATE, VERIFIER, deadline)` on a thread; also whether it was seen waiting.
    fn start_with(deadline: Duration) -> (std::thread::JoinHandle<Result<(), String>>, bool) {
        let handle = std::thread::spawn(move || spotify_app::sign_in_with(STATE, VERIFIER, deadline));
        let waiting = wait_for("the sign-in to wait", || spotify_app::state() == Link::Waiting);
        (handle, waiting)
    }

    /// The redirect port from the child's config.
    fn port() -> u16 {
        redirect_port(&spotify_app::config().expect("config").redirect_uri).expect("port")
    }

    fn wait_for(what: &str, mut ready: impl FnMut() -> bool) -> bool {
        let started = Instant::now();
        while !ready() {
            if started.elapsed() > Duration::from_secs(5) {
                eprintln!("gave up waiting for {what}");
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// Starts the sign-in on a thread; also whether it was seen waiting.
    fn start() -> (std::thread::JoinHandle<Result<(), String>>, bool) {
        let handle = std::thread::spawn(spotify_app::sign_in);
        let waiting = wait_for("the sign-in to wait", || spotify_app::state() == Link::Waiting);
        (handle, waiting)
    }

    /// What the sign-in listener answers a browser's `GET target`: (status line, page).
    fn browser(target: &str) -> (String, String) {
        let mut conn = None;
        wait_for("the listener", || {
            conn = TcpStream::connect(("127.0.0.1", port())).ok();
            conn.is_some()
        });
        let mut conn = conn.expect("the sign-in listener accepts");
        write!(conn, "GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: text/html\r\n\r\n").unwrap();
        let mut answer = String::new();
        conn.read_to_string(&mut answer).unwrap();
        let (head, page) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
        (head.lines().next().unwrap_or("").to_string(), page.to_string())
    }

    fn dir_with_port(name: &str) -> PathBuf {
        let dir = fresh_dir(name);
        write_config(&dir, &format!("http://127.0.0.1:{}/callback", free_port()));
        dir
    }

    #[test]
    fn cancel_ends_the_wait_at_once() {
        const TEST: &str = "sign_in::cancel_ends_the_wait_at_once";
        if child_writes(|| {
            let (handle, waiting) = start();
            let cancelled = Instant::now();
            spotify_app::cancel_sign_in();
            let result = handle.join().unwrap();
            shown((waiting, result, cancelled.elapsed() < Duration::from_secs(2), spotify_app::state()))
        }) {
            return;
        }
        let server = Server::start(|_, _| (500, String::new()));
        let dir = dir_with_port("cancel");

        let actual = run_child(TEST, &dir, &server, &[]);

        assert_eq!(actual, shown((true, err("sign-in cancelled"), true, Link::Failed("sign-in cancelled".into()))), "(waiting, result, within 2 s, state)");
        assert_eq!(server.log(), vec![]);
        assert!(!token_file(&dir).exists());
    }

    #[test]
    fn the_redirect_with_the_right_state_and_a_code_exchanges_it_for_a_saved_token() {
        const TEST: &str = "sign_in::the_redirect_with_the_right_state_and_a_code_exchanges_it_for_a_saved_token";
        if child_writes(|| {
            let (handle, waiting) = start_with(Duration::from_secs(30));
            let answer = browser(&format!("/callback?code=AQ%2Fcode%2B9&state={STATE_IN_URL}"));
            shown((waiting, answer, handle.join().unwrap(), spotify_app::state()))
        }) {
            return;
        }
        let server = Server::start(|req, _| match req.route() {
            TOKEN => (200, token_answer("BQ-signed-in", Some("AQ-signed-in"), 3600)),
            _ => (404, String::new()),
        });
        let port = free_port();
        let dir = fresh_dir("sign_in_done");
        write_config(&dir, &format!("http://127.0.0.1:{port}/callback"));

        let before = unix_now();
        let actual = run_child(TEST, &dir, &server, &[]);
        let after = unix_now();

        let welcome = page("<h2>playr can now play in the Spotify app</h2><p>You can close this tab and go back to playr.</p>");
        let requests = server.requests();
        let token = saved_token(&dir).expect("a saved token");
        assert_eq!(actual, shown((true, ("HTTP/1.1 200 OK".to_string(), welcome), ok(), Link::SignedIn)), "(waiting, page, result, state)");
        assert_eq!(server.log(), [post(TOKEN)]);
        assert_eq!(
            (requests[0].body.clone(), requests[0].header("content-type")),
            (
                format!(
                    "grant_type=authorization_code&code=AQ%2Fcode%2B9&redirect_uri=http%3A%2F%2F127.0.0.1%3A{port}%2Fcallback\
                     &client_id=0123456789abcdef0123456789ABCDEF&code_verifier=dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
                ),
                Some("application/x-www-form-urlencoded")
            )
        );
        assert_eq!((token.access.as_str(), token.refresh.as_str()), ("BQ-signed-in", "AQ-signed-in"));
        assert!((before + 3600..=after + 3600).contains(&token.expires_at), "expires_at {} not 3600 s after the sign-in ({before}..={after})", token.expires_at);
    }

    #[test]
    fn cancel_while_the_code_is_being_exchanged_keeps_no_token() {
        const TEST: &str = "sign_in::cancel_while_the_code_is_being_exchanged_keeps_no_token";
        if child_writes(|| {
            let (handle, waiting) = start_with(Duration::from_secs(30));
            let (status, _) = browser(&format!("/callback?code=AQ-code-3&state={STATE_IN_URL}"));
            spotify_app::cancel_sign_in();
            let result = handle.join().unwrap();
            shown((waiting, status, result, spotify_app::state(), token_file(&test_dir()).exists()))
        }) {
            return;
        }
        let server = Server::start(|req, _| match req.route() {
            TOKEN => {
                std::thread::sleep(Duration::from_secs(1));
                (200, token_answer("BQ-too-late", Some("AQ-too-late"), 3600))
            }
            _ => (404, String::new()),
        });
        let dir = dir_with_port("cancel_exchange");

        let actual = run_child(TEST, &dir, &server, &[]);

        let cancelled = "sign-in cancelled";
        assert_eq!(actual, shown((true, "HTTP/1.1 200 OK", err(cancelled), Link::Failed(cancelled.into()), false)), "(waiting, page, result, state, token saved)");
        assert_eq!(server.log(), [post(TOKEN)]);
        assert!(!token_file(&dir).exists(), "a token was saved");
    }

    #[test]
    fn a_sign_in_not_finished_by_its_deadline_fails() {
        const TEST: &str = "sign_in::a_sign_in_not_finished_by_its_deadline_fails";
        if child_writes(|| {
            let started = Instant::now();
            let result = spotify_app::sign_in_with(STATE, VERIFIER, Duration::from_secs(1));
            let took = started.elapsed();
            shown((result, took >= Duration::from_secs(1) && took < Duration::from_secs(3), spotify_app::state()))
        }) {
            return;
        }
        let server = Server::start(|_, _| (500, String::new()));
        let dir = dir_with_port("deadline");

        let actual = run_child(TEST, &dir, &server, &[]);

        let late = "the sign-in was not finished in time";
        assert_eq!(actual, shown((err(late), true, Link::Failed(late.into()))), "(result, after 1 s and before 3 s, state)");
        assert_eq!(server.log(), vec![]);
    }

    #[test]
    fn a_refusal_carrying_the_right_state_is_answered_with_the_reason_and_ends_the_sign_in() {
        const TEST: &str = "sign_in::a_refusal_carrying_the_right_state_is_answered_with_the_reason_and_ends_the_sign_in";
        if child_writes(|| {
            let (handle, waiting) = start_with(Duration::from_secs(30));
            let answer = browser(&std::env::var("PLAYR_TEST_TARGET").unwrap());
            shown((waiting, answer, handle.join().unwrap(), spotify_app::state()))
        }) {
            return;
        }
        let cases = [
            ("declined", format!("/callback?error=access_denied&state={STATE_IN_URL}"), "the sign-in was declined"),
            ("another refusal", format!("/callback?error=temporarily_unavailable&state={STATE_IN_URL}"), "Spotify refused the sign-in (temporarily_unavailable)"),
        ];
        let mut bad = Vec::new();
        for (i, (case, target, reason)) in cases.into_iter().enumerate() {
            let server = Server::start(|_, _| (500, String::new()));
            let dir = dir_with_port(&format!("refusal_{i}"));
            let actual = run_child(TEST, &dir, &server, &[("PLAYR_TEST_TARGET", &target)]);
            let wanted = shown((true, refused_page(reason), err(reason), Link::Failed(reason.into())));
            expect!(bad, actual == wanted, "{case}:\n  got      {actual}\n  expected {wanted}");
            expect!(bad, server.log().is_empty(), "{case}: asked the accounts service {:?}", server.log());
            expect!(bad, !token_file(&dir).exists(), "{case}: a token was saved");
        }
        finish(bad);
    }

    #[test]
    fn a_request_without_the_right_state_is_turned_away_and_the_sign_in_keeps_waiting() {
        const TEST: &str = "sign_in::a_request_without_the_right_state_is_turned_away_and_the_sign_in_keeps_waiting";
        if child_writes(|| {
            let (handle, waiting) = start_with(Duration::from_secs(30));
            let answer = browser(&std::env::var("PLAYR_TEST_TARGET").unwrap());
            let still = spotify_app::state();
            spotify_app::cancel_sign_in();
            shown((waiting, answer, still, handle.join().unwrap()))
        }) {
            return;
        }
        let cases = [
            ("a code under a foreign state", "/callback?code=AQ-code-7&state=not-this-sign-in"),
            ("a refusal under a foreign state", "/callback?error=access_denied&state=not-this-sign-in"),
            ("a refusal without a state", "/callback?error=access_denied"),
        ];
        let mut bad = Vec::new();
        for (i, (case, target)) in cases.into_iter().enumerate() {
            let server = Server::start(|_, _| (500, String::new()));
            let dir = dir_with_port(&format!("foreign_{i}"));
            let actual = run_child(TEST, &dir, &server, &[("PLAYR_TEST_TARGET", target)]);
            let wanted = shown((true, refused_page(FOREIGN), Link::Waiting, err("sign-in cancelled")));
            expect!(bad, actual == wanted, "{case}:\n  got      {actual}\n  expected {wanted}");
            expect!(bad, server.log().is_empty(), "{case}: asked the accounts service {:?}", server.log());
        }
        finish(bad);
    }

    #[test]
    fn the_browsers_icon_request_and_a_second_sign_in_leave_the_first_waiting() {
        const TEST: &str = "sign_in::the_browsers_icon_request_and_a_second_sign_in_leave_the_first_waiting";
        if child_writes(|| {
            let (handle, waiting) = start();
            let icon = browser("/favicon.ico");
            let second = spotify_app::sign_in();
            let still = spotify_app::state();
            spotify_app::cancel_sign_in();
            shown((waiting, icon.0, second, still, handle.join().unwrap()))
        }) {
            return;
        }
        let server = Server::start(|_, _| (500, String::new()));
        let dir = dir_with_port("icon");

        let actual = run_child(TEST, &dir, &server, &[]);

        assert_eq!(actual, shown((true, "HTTP/1.1 404 Not Found", err("already waiting for the browser"), Link::Waiting, err("sign-in cancelled"))));
    }

    #[test]
    fn a_taken_redirect_port_fails_the_sign_in() {
        const TEST: &str = "sign_in::a_taken_redirect_port_fails_the_sign_in";
        if child_writes(|| {
            let _taken = TcpListener::bind(("127.0.0.1", port())).unwrap();
            let result = spotify_app::sign_in();
            shown((result.clone(), spotify_app::state() == Link::Failed(result.unwrap_err())))
        }) {
            return;
        }
        let dir = dir_with_port("port_taken");
        let port = redirect_port(&parse_config(&std::fs::read_to_string(config_file(&dir)).unwrap()).unwrap().redirect_uri).unwrap();

        let actual = run_child_with(TEST, &dir, "http://127.0.0.1:9", &[], &[]);

        // The bracket holds the operating system's words for the taken port.
        let prefix = format!("(Err(\"port {port} for the sign-in is taken (");
        assert!(actual.starts_with(&prefix) && actual.ends_with(")\"), true)") && actual.len() > prefix.len() + 10, "{actual}");
    }

    #[test]
    fn without_a_config_the_sign_in_names_the_missing_file() {
        const TEST: &str = "sign_in::without_a_config_the_sign_in_names_the_missing_file";
        if child_writes(|| shown(spotify_app::sign_in())) {
            return;
        }
        let dir = fresh_dir("sign_in_no_config");

        let actual = run_child_with(TEST, &dir, "http://127.0.0.1:9", &[], &[]);

        let expected = format!("Native needs a Spotify developer app: put its client_id and redirect_uri in {}", config_file(&dir).display());
        assert_eq!(actual, shown(err(&expected)));
    }
}
