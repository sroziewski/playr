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
    parse_config, parse_saved_token, parse_token, pick_device, play_body, redirect_port,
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
        if child_writes(|| shown((play_track(), spotify_app::control(Control::Next), spotify_app::playback_here()))) {
            return;
        }
        let server = Server::start(|_, _| (200, String::new()));
        let dir = fresh_dir("not_signed_in");
        write_config(&dir, "http://127.0.0.1:5589/cb");

        let actual = run_child(TEST, &dir, &server, &[]);

        let refused = "not signed in to Spotify for Native".to_string();
        assert_eq!(actual, shown((Err::<(), _>(refused.clone()), Err::<(), _>(refused.clone()), Err::<Option<spotify_app::Playback>, _>(refused))));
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
    pub(super) fn dns_host_name() -> String {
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
}

// ---------------------------------------------------------------------------------------------
// What the Spotify app on this computer plays (`GET /v1/me/player`), the card's buttons, and
// stopping the app when playr starts playing something itself (`spotify_remote::Remote`).

mod here {
    use super::*;
    use eframe::egui;
    use playr::spotify_app::{Playback, Stopped, is_this_computer, parse_playback, parse_playback_here};
    use playr::spotify_remote::{
        Cmd, Remote, UNMUTE_VOLUME, VOLUME_STEP, label, mute_target, next_check, playr_resumed, playr_took_over, position_at, stop_note, volume_step,
    };
    use std::sync::atomic::AtomicU64;

    const PLAYER: &str = "/v1/me/player";
    const PAUSE: &str = "/v1/me/player/pause";
    const SEEK: &str = "/v1/me/player/seek";
    /// The app's player id in `GET /v1/me/player`: has a `+`, so an id sent unescaped is caught.
    const DEVICE_ID: &str = "dev+77";
    const ON_DEVICE: &str = "device_id=dev%2B77";
    const PAUSE_HERE: &str = "/v1/me/player/pause?device_id=dev%2B77";
    const PROGRESS: u64 = 61_000;
    const DURATION: u64 = 238_000;
    const PAUSED: &str = "Paused the Spotify app";
    const CLOSED: &str = "Closed the Spotify app playr had started";
    const SERVER_ERROR: &str = r#"{"error":{"status":500,"message":"Server error"}}"#;
    const REFUSED_500: &str = "Spotify refused it (500: Server error)";
    const PREMIUM_REFUSAL: &str = r#"{"error":{"status":403,"message":"Player command failed: Premium required","reason":"PREMIUM_REQUIRED"}}"#;
    /// How long each step of a scenario ticks. Three steps stay below the 5 s between reads
    /// while a long song plays, so every request in a scenario's log is one a step caused.
    const STEP: Duration = Duration::from_millis(1200);
    /// Not Spotify's: the fake of [`spotify`] answers it with how many other requests it has
    /// got so far (each counted after it was logged), so a test can wait for one to arrive.
    const SEEN: &str = "/test/requests-seen";

    /// `GET /v1/me/player` as Spotify answers it while a song by two plays on `device`.
    fn player_answer(device: &str, playing: bool, progress_ms: u64) -> String {
        player_answer_of(device, "Computer", playing, progress_ms, false)
    }

    /// `bare`: the song has neither artists nor album.
    fn player_answer_of(device: &str, kind: &str, playing: bool, progress_ms: u64, bare: bool) -> String {
        let mut answer = json!({
            "device": { "id": DEVICE_ID, "name": device, "type": kind, "is_active": true, "volume_percent": 64 },
            "shuffle_state": false,
            "repeat_state": "off",
            "timestamp": 1_700_000_000_123u64,
            "progress_ms": progress_ms,
            "is_playing": playing,
            "currently_playing_type": "track",
            "item": {
                "type": "track",
                "name": "Jóga",
                "duration_ms": DURATION,
                "artists": [{ "name": "Björk", "id": "a1" }, { "name": "Guest Two", "id": "a2" }],
                "album": { "name": "Homogenic", "id": "al1" }
            }
        });
        if bare {
            let item = answer["item"].as_object_mut().unwrap();
            item.remove("artists");
            item.remove("album");
        }
        answer.to_string()
    }

    fn joga(device: &str, playing: bool) -> Playback {
        Playback {
            id: DEVICE_ID.into(),
            device: device.into(),
            playing,
            progress_ms: PROGRESS,
            duration_ms: DURATION,
            title: "Jóga".into(),
            by: "Björk, Guest Two".into(),
            album: "Homogenic".into(),
            volume: Some(64),
        }
    }

    /// (status, body) of a fake answer.
    type Answer = (u16, &'static str);
    type StopResult = Result<Stopped, String>;
    /// (method, path) of each request, in order.
    type Log = Vec<(String, String)>;
    type ReadHere = Result<Option<Playback>, String>;
    /// The notes said in a step (each with whether the card was gone) and the card after it.
    type Step = (Vec<(String, bool)>, Card);
    /// (title line, playing) as expected.
    type Line<'a> = Option<(&'a str, bool)>;
    /// The fewest and the most reads allowed.
    type Reads = (usize, usize);

    /// What the fake Spotify plays and how it answers.
    #[derive(Clone, Copy)]
    struct Scene {
        /// The player's name in `GET /v1/me/player`; `None`: 204, nothing loaded.
        device: Option<&'static str>,
        /// The player's `type`.
        kind: &'static str,
        playing: bool,
        progress_ms: u64,
        /// `GET /v1/me/player` is refused with a 500.
        read_refused: bool,
        /// The answer to `PUT /pause`; a 2xx one pauses.
        pause: Answer,
        /// A pause taken leaves nothing loaded (204): the app was closed.
        gone_when_paused: bool,
        /// The song has neither artists nor album.
        bare: bool,
        /// How long `GET /v1/me/player` and `PUT /pause` take to answer.
        read_delay_ms: u64,
        pause_delay_ms: u64,
        /// The player's volume; `None`: it cannot be set.
        volume: Option<u8>,
        /// The answer to `PUT /volume`; a 2xx one sets it.
        set_volume: Answer,
        /// `GET /v1/me/player` is refused with a 500 after this many reads.
        reads_allowed: usize,
    }

    const PLAYING_HERE: Scene = Scene {
        device: Some(HOST),
        kind: "Computer",
        playing: true,
        progress_ms: PROGRESS,
        read_refused: false,
        pause: (204, ""),
        gone_when_paused: false,
        bare: false,
        read_delay_ms: 0,
        pause_delay_ms: 0,
        volume: Some(64),
        set_volume: (204, ""),
        reads_allowed: usize::MAX,
    };
    const PAUSED_HERE: Scene = Scene { playing: false, ..PLAYING_HERE };
    const NOTHING: Scene = Scene { device: None, ..PLAYING_HERE };
    const READ_REFUSED: Scene = Scene { read_refused: true, ..PLAYING_HERE };

    /// The route of `req`, which is counted in `seen` unless it asks for that count ([`SEEN`]).
    fn counted<'a>(req: &'a super::fake::Req, seen: &AtomicU64) -> &'a str {
        if req.route() != SEEN {
            seen.fetch_add(1, Ordering::SeqCst);
        }
        req.route()
    }

    /// A fake Web API holding what `scene` plays: a pause, play or seek changes what the next
    /// read sees. Its device list shows the app's player once `app_started` exists.
    fn spotify(scene: Scene, app_started: Option<PathBuf>) -> Server {
        let playing = Arc::new(AtomicBool::new(scene.playing));
        let progress = Arc::new(AtomicU64::new(scene.progress_ms));
        let gone = Arc::new(AtomicBool::new(false));
        let volume = Arc::new(AtomicU64::new(scene.volume.unwrap_or(0).into()));
        let reads = AtomicU64::new(0);
        let seen = AtomicU64::new(0);
        Server::start(move |req, _| match (req.method.as_str(), counted(req, &seen)) {
            ("GET", SEEN) => (200, seen.load(Ordering::SeqCst).to_string()),
            ("GET", PLAYER) => {
                std::thread::sleep(Duration::from_millis(scene.read_delay_ms));
                let read = reads.fetch_add(1, Ordering::SeqCst) as usize;
                match scene.device {
                    _ if scene.read_refused || read >= scene.reads_allowed => (500, SERVER_ERROR.into()),
                    Some(d) if !gone.load(Ordering::SeqCst) => {
                        let answer = player_answer_of(d, scene.kind, playing.load(Ordering::SeqCst), progress.load(Ordering::SeqCst), scene.bare);
                        let mut answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
                        answer["device"]["volume_percent"] = json!(volume.load(Ordering::SeqCst));
                        answer["device"]["supports_volume"] = json!(scene.volume.is_some());
                        (200, answer.to_string())
                    }
                    _ => (204, String::new()),
                }
            }
            ("GET", DEVICES) => (200, if app_started.as_ref().is_some_and(|m| m.exists()) { crowded_devices() } else { web_player_only() }),
            ("PUT", PAUSE) => {
                std::thread::sleep(Duration::from_millis(scene.pause_delay_ms));
                if (200..300).contains(&scene.pause.0) {
                    playing.store(false, Ordering::SeqCst);
                    gone.store(scene.gone_when_paused, Ordering::SeqCst);
                }
                (scene.pause.0, scene.pause.1.into())
            }
            ("PUT", PLAY) => {
                if req.path != PLAY_ON_APP {
                    playing.store(true, Ordering::SeqCst);
                }
                (204, String::new())
            }
            ("PUT", SEEK) => {
                if let Some(ms) = req.path.split_once("position_ms=").and_then(|(_, v)| v.split('&').next()?.parse().ok()) {
                    progress.store(ms, Ordering::SeqCst);
                }
                (204, String::new())
            }
            ("PUT", VOLUME) => {
                let percent = req.path.split_once("volume_percent=").and_then(|(_, v)| v.split('&').next()?.parse().ok());
                if let (true, Some(percent)) = ((200..300).contains(&scene.set_volume.0), percent) {
                    volume.store(percent, Ordering::SeqCst);
                }
                (scene.set_volume.0, scene.set_volume.1.into())
            }
            ("POST", _) => (204, String::new()),
            _ => (404, String::new()),
        })
    }

    // -----------------------------------------------------------------------------------------
    // Mute.

    const VOLUME: &str = "/v1/me/player/volume";

    fn put_volume(percent: u8) -> (String, String) {
        put(&format!("{VOLUME}?volume_percent={percent}&{ON_DEVICE}"))
    }

    #[test]
    fn the_volume_is_read_from_the_player_unless_it_cannot_be_set() {
        let cases = [
            ("no statement whether it can be set", json!({ "volume_percent": 37 }), Some(37)),
            ("settable", json!({ "volume_percent": 41, "supports_volume": true }), Some(41)),
            ("not settable", json!({ "volume_percent": 43, "supports_volume": false }), None),
            ("silent", json!({ "volume_percent": 0, "supports_volume": true }), Some(0)),
            ("at most", json!({ "volume_percent": 100 }), Some(100)),
            ("just above", json!({ "volume_percent": 101 }), Some(100)),
            ("more than a byte holds", json!({ "volume_percent": 300 }), Some(100)),
            ("absent", json!({ "supports_volume": true }), None),
            ("null", json!({ "volume_percent": null }), None),
            ("text", json!({ "volume_percent": "37" }), None),
        ];
        let mut bad = Vec::new();
        for (case, device, expected) in cases {
            let answer = json!({ "device": device, "item": { "name": "Song V", "duration_ms": 1000 } }).to_string();
            let actual = parse_playback(&answer).map(|p| p.volume);
            expect!(bad, actual == Some(expected), "{case}: {device} gives {actual:?}, expected Some({expected:?})");
        }
        finish(bad);
    }

    #[test]
    fn setting_the_volume_is_a_put_with_the_percent_and_the_escaped_player_and_a_refusal_is_returned() {
        const TEST: &str = "here::setting_the_volume_is_a_put_with_the_percent_and_the_escaped_player_and_a_refusal_is_returned";
        if child_writes(|| {
            shown([
                spotify_app::set_volume(37, Some(DEVICE_ID)),
                spotify_app::set_volume(0, None),
                spotify_app::set_volume(100, Some("")),
                spotify_app::set_volume(101, None),
                spotify_app::set_volume(255, Some(DEVICE_ID)),
                spotify_app::set_volume(11, None),
                spotify_app::set_volume(12, None),
            ])
        }) {
            return;
        }
        let server = Server::start(|req, _| match req.path.rsplit_once('=').map(|(_, v)| v) {
            Some("11") => (403, PREMIUM_REFUSAL.into()),
            Some("12") => (500, SERVER_ERROR.into()),
            _ => (204, String::new()),
        });
        let dir = signed_in_dir("set_volume");

        let actual = run_child(TEST, &dir, &server, &[]);

        assert_eq!(actual, shown([ok(), ok(), ok(), ok(), ok(), err(PREMIUM_NEEDED), err(REFUSED_500)]));
        let bare = |percent: u8| put(&format!("{VOLUME}?volume_percent={percent}"));
        assert_eq!(server.log(), [put_volume(37), bare(0), bare(100), bare(100), put_volume(100), bare(11), bare(12)]);
    }

    #[test]
    fn mute_silences_a_player_with_sound_and_brings_back_a_silent_one() {
        assert_eq!(UNMUTE_VOLUME, 50);
        let cases = [
            (64, None, 0),
            (64, Some(30), 0),
            (1, None, 0),
            (100, Some(0), 0),
            (0, Some(64), 64),
            (0, Some(1), 1),
            (0, Some(0), 50),
            (0, None, 50),
        ];
        let mut bad = Vec::new();
        for (volume, before, expected) in cases {
            let actual = mute_target(volume, before);
            expect!(bad, actual == expected, "mute_target({volume}, {before:?}) = {actual}, expected {expected}");
        }
        finish(bad);
    }

    /// The child's side of [`mute_acts_on_the_shown_player`]: the notes said and the card's
    /// volume (`None`: no card) after each step.
    fn run_mute_script(script: &str) -> String {
        let ctx = egui::Context::default();
        let mut remote = Remote::default();
        let mut said = Vec::new();
        let mut volumes = Vec::new();
        let mut run = |action: &str| {
            match action {
                "mute" => remote.command(&ctx, Cmd::ToggleMute),
                "next" => remote.command(&ctx, Cmd::Next),
                "stop" => remote.command(&ctx, Cmd::Stop),
                "check" => remote.check_soon(),
                "off" => said.extend(tick_for(&mut remote, &ctx, off(""), Duration::from_millis(100))),
                "tick" => said.extend(tick_for(&mut remote, &ctx, halted(""), STEP)),
                "pause" => remote.command(&ctx, Cmd::PlayPause),
                "frame" => said.extend(remote.tick(&ctx, "", false, true).map(|note| (note, remote.shown().is_none()))),
                other => match other.split_once(' ') {
                    Some(("vol", percent)) => remote.command(&ctx, Cmd::Volume(percent.parse().expect("a percent"))),
                    // The requests of the actions before are made on their own threads: the
                    // next action's request is logged after them only once they have arrived.
                    Some(("seen", count)) => wait_until_spotify_saw(count.parse().expect("a count")),
                    _ => panic!("unknown action {other}"),
                },
            }
            volumes.push(remote.shown().map(|(p, _)| p.volume));
        };
        script.split(", ").for_each(&mut run);
        shown((said.into_iter().map(|(note, _)| note).collect::<Vec<_>>(), volumes))
    }

    /// How many requests the fake Spotify of [`spotify`] has got, asked of it on [`SEEN`].
    fn requests_seen() -> usize {
        let base = std::env::var(spotify_app::API_ENV).expect("the fake Spotify's address");
        let mut conn = TcpStream::connect(base.trim_start_matches("http://")).expect("reach the fake Spotify");
        conn.write_all(format!("GET {SEEN} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
        let mut answer = String::new();
        conn.read_to_string(&mut answer).unwrap();
        answer.rsplit("\r\n\r\n").next().and_then(|body| body.parse().ok()).unwrap_or_else(|| panic!("no count in {answer:?}"))
    }

    fn wait_until_spotify_saw(count: usize) {
        let started = Instant::now();
        while requests_seen() < count {
            assert!(started.elapsed() < Duration::from_secs(10), "the fake Spotify got {} request(s) in 10 s, not {count}", requests_seen());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// (script, scene, notes, volume after each action, requests)
    type MuteCase =(&'static str, Scene, Vec<String>, Vec<Option<Option<u8>>>, Log);

    fn check_mute(test: &str, name: &str, cases: Vec<MuteCase>) {
        let mut bad = Vec::new();
        for (i, (script, scene, notes, volumes, expected_log)) in cases.into_iter().enumerate() {
            let server = spotify(scene, None);
            let dir = signed_in_dir(&format!("{name}_{i}"));
            let actual = run_child(test, &dir, &server, &[("PLAYR_TEST_SCRIPT", script)]);
            let wanted = shown((notes, volumes));
            let log: Log = server.log().into_iter().filter(|(_, path)| path != SEEN).collect();
            expect!(bad, actual == wanted, "{script} from {:?}: (notes, volumes) = {actual}, expected {wanted}", scene.volume);
            expect!(bad, log == expected_log, "{script} from {:?}: requests {log:?}, expected {expected_log:?}", scene.volume);
        }
        finish(bad);
    }

    #[test]
    fn mute_acts_on_the_shown_player() {
        const TEST: &str = "here::mute_acts_on_the_shown_player";
        if child_writes(|| run_mute_script(&std::env::var("PLAYR_TEST_SCRIPT").unwrap())) {
            return;
        }
        let v = |volume: u8| Some(Some(volume));
        let silent = Scene { volume: Some(0), ..PLAYING_HERE };
        let fixed = Scene { volume: None, ..PLAYING_HERE };
        let next = || post(&format!("/v1/me/player/next?{ON_DEVICE}"));
        let read = || get(PLAYER);
        check_mute(
            TEST,
            "remote_mute",
            vec![
                (
                    "tick, mute, tick, mute, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![v(64), v(0), v(0), v(64), v(64)],
                    vec![read(), put_volume(0), read(), put_volume(64), read()],
                ),
                ("tick, mute, tick", silent, vec![], vec![v(0), v(50), v(50)], vec![read(), put_volume(50), read()]),
                ("tick, mute, tick", fixed, vec![], vec![Some(None); 3], vec![read()]),
                ("tick, mute, tick", NOTHING, vec![], vec![None; 3], vec![read()]),
                // A press while the one before is still on its way.
                ("tick, mute, mute, tick", PLAYING_HERE, vec![], vec![v(64), v(0), v(0), v(0)], vec![read(), put_volume(0), read()]),
                ("tick, next, mute, tick", PLAYING_HERE, vec![], vec![v(64); 4], vec![read(), next(), read()]),
                // The volume before the mute outlives the Remote being off.
                (
                    "tick, mute, tick, off, tick, mute, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![v(64), v(0), v(0), None, v(0), v(64), v(64)],
                    vec![read(), put_volume(0), read(), read(), put_volume(64), read()],
                ),
            ],
        );
    }

    #[test]
    fn a_failed_mute_is_told_and_a_failed_routine_check_is_not() {
        const TEST: &str = "here::a_failed_mute_is_told_and_a_failed_routine_check_is_not";
        if child_writes(|| run_mute_script(&std::env::var("PLAYR_TEST_SCRIPT").unwrap())) {
            return;
        }
        let v = |volume: u8| Some(Some(volume));
        let refused = Scene { set_volume: (403, PREMIUM_REFUSAL), ..PLAYING_HERE };
        check_mute(
            TEST,
            "remote_mute_failed",
            vec![
                // Spotify is read again at once, so the card is back at the real volume.
                (
                    "tick, mute, tick",
                    refused,
                    vec![format!("Spotify: {PREMIUM_NEEDED}")],
                    vec![v(64), v(0), v(64)],
                    vec![get(PLAYER), put_volume(0), get(PLAYER)],
                ),
                ("tick", READ_REFUSED, vec![], vec![None], vec![get(PLAYER)]),
                // The check after a mute that got through: silent again.
                (
                    "tick, mute, tick, check, tick",
                    Scene { reads_allowed: 2, ..PLAYING_HERE },
                    vec![],
                    vec![v(64), v(0), v(0), v(0), v(0)],
                    vec![get(PLAYER), put_volume(0), get(PLAYER), get(PLAYER)],
                ),
            ],
        );
    }

    #[test]
    fn mute_does_nothing_while_the_app_is_being_stopped() {
        const TEST: &str = "here::mute_does_nothing_while_the_app_is_being_stopped";
        if child_writes(|| run_mute_script(&std::env::var("PLAYR_TEST_SCRIPT").unwrap())) {
            return;
        }
        check_mute(
            TEST,
            "remote_mute_stopping",
            vec![(
                "tick, stop, mute, tick",
                Scene { pause_delay_ms: 400, ..PLAYING_HERE },
                vec![PAUSED.into()],
                vec![Some(Some(64)); 4],
                vec![get(PLAYER), put(PAUSE_HERE), get(PLAYER)],
            )],
        );
    }

    // -----------------------------------------------------------------------------------------
    // Volume. The scripts are the mute ones (see `run_mute_script`) with "vol N": the card's
    // slider or a volume key asking for N percent.

    fn vol(volume: u8) -> Option<Option<u8>> {
        Some(Some(volume))
    }

    fn mute_script_of_the_child() -> String {
        run_mute_script(&std::env::var("PLAYR_TEST_SCRIPT").unwrap())
    }

    #[test]
    fn a_volume_is_put_to_the_shown_player_capped_at_100_unless_it_is_there_already_or_cannot_be_set() {
        const TEST: &str = "here::a_volume_is_put_to_the_shown_player_capped_at_100_unless_it_is_there_already_or_cannot_be_set";
        if child_writes(mute_script_of_the_child) {
            return;
        }
        let read = || get(PLAYER);
        let silent = Scene { volume: Some(0), ..PLAYING_HERE };
        let loudest = Scene { volume: Some(100), ..PLAYING_HERE };
        let fixed = Scene { volume: None, ..PLAYING_HERE };
        check_mute(
            TEST,
            "remote_volume",
            vec![
                ("tick, vol 30, tick", PLAYING_HERE, vec![], vec![vol(64), vol(30), vol(30)], vec![read(), put_volume(30), read()]),
                ("tick, vol 0, tick", PLAYING_HERE, vec![], vec![vol(64), vol(0), vol(0)], vec![read(), put_volume(0), read()]),
                ("tick, vol 100, tick", PLAYING_HERE, vec![], vec![vol(64), vol(100), vol(100)], vec![read(), put_volume(100), read()]),
                ("tick, vol 101, tick", PLAYING_HERE, vec![], vec![vol(64), vol(100), vol(100)], vec![read(), put_volume(100), read()]),
                ("tick, vol 255, tick", PLAYING_HERE, vec![], vec![vol(64), vol(100), vol(100)], vec![read(), put_volume(100), read()]),
                // One after the other, each answered before the next.
                (
                    "tick, vol 30, tick, vol 31, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![vol(64), vol(30), vol(30), vol(31), vol(31)],
                    vec![read(), put_volume(30), read(), put_volume(31), read()],
                ),
                // Where the player already is.
                ("tick, vol 64, tick", PLAYING_HERE, vec![], vec![vol(64); 3], vec![read()]),
                ("tick, vol 0, tick", silent, vec![], vec![vol(0); 3], vec![read()]),
                ("tick, vol 130, tick", loudest, vec![], vec![vol(100); 3], vec![read()]),
                ("tick, vol 30, tick", fixed, vec![], vec![Some(None); 3], vec![read()]),
                ("tick, vol 30, tick", NOTHING, vec![], vec![None; 3], vec![read()]),
            ],
        );
    }

    #[test]
    fn volumes_asked_while_a_command_is_on_its_way_wait_and_only_the_last_is_sent_after_its_answer() {
        const TEST: &str = "here::volumes_asked_while_a_command_is_on_its_way_wait_and_only_the_last_is_sent_after_its_answer";
        if child_writes(mute_script_of_the_child) {
            return;
        }
        let read = || get(PLAYER);
        let next = || post(&format!("/v1/me/player/next?{ON_DEVICE}"));
        check_mute(
            TEST,
            "remote_volume_waiting",
            vec![
                // The card shows each at once; 40 is never sent.
                (
                    "tick, vol 30, vol 40, vol 20, tick, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![vol(64), vol(30), vol(40), vol(20), vol(20), vol(20)],
                    vec![read(), put_volume(30), read(), put_volume(20), read()],
                ),
                (
                    "tick, vol 30, vol 140, tick, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![vol(64), vol(30), vol(100), vol(100), vol(100)],
                    vec![read(), put_volume(30), read(), put_volume(100), read()],
                ),
                // Back to where the player was before the one on its way.
                (
                    "tick, vol 30, vol 64, tick, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![vol(64), vol(30), vol(64), vol(64), vol(64)],
                    vec![read(), put_volume(30), read(), put_volume(64), read()],
                ),
                // The last one asked is what the one on its way has set by then.
                (
                    "tick, vol 30, vol 40, vol 30, tick, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![vol(64), vol(30), vol(40), vol(30), vol(30), vol(30)],
                    vec![read(), put_volume(30), read()],
                ),
                // Behind a button that is not a volume.
                (
                    "tick, next, vol 40, tick, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![vol(64), vol(64), vol(40), vol(40), vol(40)],
                    vec![read(), next(), read(), put_volume(40), read()],
                ),
                // Another button pressed while the 40 waits: it goes out at once, beside the 30,
                // and the 40 follows its answer. (The second read is the 30's own.)
                (
                    "tick, vol 30, vol 40, seen 2, next, tick, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![vol(64), vol(30), vol(40), vol(40), vol(40), vol(40), vol(40)],
                    vec![read(), put_volume(30), next(), read(), read(), put_volume(40), read()],
                ),
                // The answer says the app is gone (the pause closed it): the 40 is not sent.
                (
                    "tick, pause, vol 40, tick, tick",
                    Scene { gone_when_paused: true, ..PLAYING_HERE },
                    vec![],
                    vec![vol(64), vol(64), vol(40), None, None],
                    vec![read(), put(PAUSE_HERE), read()],
                ),
                // Asked while a routine read is on its way (it takes 0.6 s here): sent at once,
                // as that read is no change that it could overtake; the read's answer is dropped.
                (
                    "tick, check, frame, seen 2, vol 30, tick, tick",
                    Scene { read_delay_ms: 600, ..PLAYING_HERE },
                    vec![],
                    vec![vol(64), vol(64), vol(64), vol(64), vol(30), vol(30), vol(30)],
                    vec![read(), read(), put_volume(30), read()],
                ),
                // A mute pressed while a volume is on its way is dropped, as behind any button.
                ("tick, vol 30, mute, tick", PLAYING_HERE, vec![], vec![vol(64), vol(30), vol(30), vol(30)], vec![read(), put_volume(30), read()]),
                // Native switched off: the read after the 30 still comes, the 40 never goes out.
                (
                    "tick, vol 30, vol 40, seen 2, off, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![vol(64), vol(30), vol(40), vol(40), None, vol(30)],
                    vec![read(), put_volume(30), read(), read()],
                ),
            ],
        );
    }

    #[test]
    fn no_volume_is_sent_while_the_app_is_being_stopped_and_a_stop_drops_the_waiting_one() {
        const TEST: &str = "here::no_volume_is_sent_while_the_app_is_being_stopped_and_a_stop_drops_the_waiting_one";
        if child_writes(mute_script_of_the_child) {
            return;
        }
        let read = || get(PLAYER);
        check_mute(
            TEST,
            "remote_volume_stopping",
            vec![
                (
                    "tick, stop, vol 30, tick",
                    Scene { pause_delay_ms: 400, ..PLAYING_HERE },
                    vec![PAUSED.into()],
                    vec![vol(64); 4],
                    vec![read(), put(PAUSE_HERE), read()],
                ),
                // The 30 was sent before the stop and its read still comes (the third); the
                // waiting 40 is gone, and the read after the stop shows what Spotify has.
                (
                    "tick, vol 30, vol 40, seen 2, stop, tick",
                    PLAYING_HERE,
                    vec![PAUSED.into()],
                    vec![vol(64), vol(30), vol(40), vol(40), vol(40), vol(30)],
                    vec![read(), put_volume(30), put(PAUSE_HERE), read(), read()],
                ),
            ],
        );
    }

    #[test]
    fn sliding_to_silence_remembers_the_volume_it_left_for_the_next_unmute() {
        const TEST: &str = "here::sliding_to_silence_remembers_the_volume_it_left_for_the_next_unmute";
        if child_writes(mute_script_of_the_child) {
            return;
        }
        assert_eq!(UNMUTE_VOLUME, 50);
        let read = || get(PLAYER);
        check_mute(
            TEST,
            "remote_volume_silence",
            vec![
                (
                    "tick, vol 0, tick, mute, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![vol(64), vol(0), vol(0), vol(64), vol(64)],
                    vec![read(), put_volume(0), read(), put_volume(64), read()],
                ),
                // Down to 5 first: silence is left from 5, not from the 64 at the start.
                (
                    "tick, vol 5, tick, vol 0, tick, mute, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![vol(64), vol(5), vol(5), vol(0), vol(0), vol(5), vol(5)],
                    vec![read(), put_volume(5), read(), put_volume(0), read(), put_volume(5), read()],
                ),
                // A drag: the 2 and the 0 wait behind the 30. Silence is left from the 64 before
                // the drag, not from its last step.
                (
                    "tick, vol 30, vol 2, vol 0, tick, tick, mute, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![vol(64), vol(30), vol(2), vol(0), vol(0), vol(0), vol(64), vol(64)],
                    vec![read(), put_volume(30), read(), put_volume(0), read(), put_volume(64), read()],
                ),
                // The drag ends where its first step had put the player (nothing more to send),
                // so the 0 after it leaves 30, not the 64 before the drag.
                (
                    "tick, vol 30, vol 40, vol 30, tick, tick, vol 0, tick, mute, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![vol(64), vol(30), vol(40), vol(30), vol(30), vol(30), vol(0), vol(0), vol(30), vol(30)],
                    vec![read(), put_volume(30), read(), put_volume(0), read(), put_volume(30), read()],
                ),
                // A stop ends a drag: the 0 after it leaves the 30 Spotify was given, not the 64
                // before the drag. (The second read after the pause is the 30's own.)
                (
                    "tick, vol 30, vol 2, seen 2, stop, tick, vol 0, tick, mute, tick",
                    PLAYING_HERE,
                    vec![PAUSED.into()],
                    vec![vol(64), vol(30), vol(2), vol(2), vol(2), vol(30), vol(0), vol(0), vol(30), vol(30)],
                    vec![read(), put_volume(30), put(PAUSE_HERE), read(), read(), put_volume(0), read(), put_volume(30), read()],
                ),
                // Asking for silence on a muted player does not forget the volume before the mute.
                (
                    "tick, mute, tick, vol 0, tick, mute, tick",
                    PLAYING_HERE,
                    vec![],
                    vec![vol(64), vol(0), vol(0), vol(0), vol(0), vol(64), vol(64)],
                    vec![read(), put_volume(0), read(), put_volume(64), read()],
                ),
                // Silent from the start: nothing to remember, so the default.
                (
                    "tick, vol 0, tick, mute, tick",
                    Scene { volume: Some(0), ..PLAYING_HERE },
                    vec![],
                    vec![vol(0), vol(0), vol(0), vol(50), vol(50)],
                    vec![read(), put_volume(50), read()],
                ),
            ],
        );
    }

    #[test]
    fn a_refused_volume_is_told_and_the_one_waiting_behind_it_is_not_sent() {
        const TEST: &str = "here::a_refused_volume_is_told_and_the_one_waiting_behind_it_is_not_sent";
        if child_writes(mute_script_of_the_child) {
            return;
        }
        let read = || get(PLAYER);
        let premium = Scene { set_volume: (403, PREMIUM_REFUSAL), ..PLAYING_HERE };
        let broken = Scene { set_volume: (500, SERVER_ERROR), ..PLAYING_HERE };
        check_mute(
            TEST,
            "remote_volume_failed",
            vec![
                // Spotify is read again at once, so the card is back at the real volume.
                (
                    "tick, vol 30, tick",
                    premium,
                    vec![format!("Spotify: {PREMIUM_NEEDED}")],
                    vec![vol(64), vol(30), vol(64)],
                    vec![read(), put_volume(30), read()],
                ),
                (
                    "tick, vol 30, vol 40, tick, tick",
                    premium,
                    vec![format!("Spotify: {PREMIUM_NEEDED}")],
                    vec![vol(64), vol(30), vol(40), vol(64), vol(64)],
                    vec![read(), put_volume(30), read()],
                ),
                (
                    "tick, vol 20, vol 10, tick, tick",
                    broken,
                    vec![format!("Spotify: {REFUSED_500}")],
                    vec![vol(64), vol(20), vol(10), vol(64), vol(64)],
                    vec![read(), put_volume(20), read()],
                ),
            ],
        );
    }

    /// Clicks the card's button labelled `label`; returns what the card reported.
    fn click_card(p: &Playback, label: &str) -> Vec<Cmd> {
        fn find(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|s| find(s, label)),
                egui::Shape::Text(t) if t.galley.text() == label => Some(t.visual_bounding_rect().center()),
                _ => None,
            }
        }
        click_card_at(p, &format!("button {label}"), |shapes| shapes.iter().find_map(|s| find(&s.shape, label)))
    }

    /// Clicks the card where `locate` points in the shapes of its first frame (`what`, for
    /// the failure when it points nowhere); returns what the card reported.
    fn click_card_at(p: &Playback, what: &str, locate: impl Fn(&[egui::epaint::ClippedShape]) -> Option<egui::Pos2>) -> Vec<Cmd> {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 500.0));
        let mut cmds = Vec::new();
        let mut at = None;
        for step in 0..4 {
            let button = |pressed| egui::Event::PointerButton {
                pos: at.unwrap_or_default(),
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let events = match step {
                1 => vec![egui::Event::PointerMoved(at.unwrap_or_default()), button(true)],
                2 => vec![button(false)],
                _ => vec![],
            };
            let input = egui::RawInput { screen_rect: Some(screen), time: Some(step as f64 * 0.1), events, ..Default::default() };
            let mut output = ctx.run_ui(input, |ui| cmds.extend(playr::ui_spotify_now::card(ui, screen, p, 12.0)));
            output.textures_delta.clear();
            if step == 0 {
                at = locate(&output.shapes);
                assert!(at.is_some(), "the card has no {what}");
            }
        }
        cmds
    }

    /// Every shape of a frame, the nested ones taken apart.
    fn flat_shapes(shapes: &[egui::epaint::ClippedShape]) -> Vec<&egui::Shape> {
        fn add<'a>(shape: &'a egui::Shape, all: &mut Vec<&'a egui::Shape>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| add(s, all)),
                other => all.push(other),
            }
        }
        let mut all = Vec::new();
        shapes.iter().for_each(|s| add(&s.shape, &mut all));
        all
    }

    /// The rail of the card's volume slider: the widest rectangle left of the text `value`
    /// in its row. (egui paints a slider's rail over the slider's whole width; the centre
    /// of the rail is the middle of the slider's range and its ends are the range's ends.)
    fn volume_rail(shapes: &[egui::epaint::ClippedShape], value: &str) -> Option<egui::Rect> {
        let all = flat_shapes(shapes);
        let text = all.iter().find_map(|s| match s {
            egui::Shape::Text(t) if t.galley.text() == value => Some(egui::Rect::from_min_size(t.pos, t.galley.size())),
            _ => None,
        })?;
        all.iter()
            .filter_map(|s| match s {
                egui::Shape::Rect(r) if r.rect.right() <= text.left() && r.rect.top() < text.bottom() && r.rect.bottom() > text.top() => Some(r.rect),
                _ => None,
            })
            .max_by(|a, b| a.width().total_cmp(&b.width()))
    }

    /// The texts of the card's volume row: a percent or the dash of a volume that cannot be set.
    fn volume_texts(p: &Playback) -> Vec<String> {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 500.0));
        let input = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
        let mut output = egui::Context::default().run_ui(input, |ui| {
            playr::ui_spotify_now::card(ui, screen, p, 12.0);
        });
        output.textures_delta.clear();
        flat_shapes(&output.shapes)
            .into_iter()
            .filter_map(|s| match s {
                egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .filter(|t| t.ends_with('%') || t == "—")
            .collect()
    }

    #[test]
    fn the_cards_volume_slider_shows_the_percent_and_a_click_on_its_rail_asks_for_the_volume_there() {
        // (volume, the text beside the slider, how far along the rail the click is, reported)
        let cases: [(Option<u8>, &str, f32, &[Cmd]); 8] = [
            (Some(64), "64%", 0.0, &[Cmd::Volume(0)]),
            (Some(64), "64%", 0.5, &[Cmd::Volume(50)]),
            (Some(64), "64%", 1.0, &[Cmd::Volume(100)]),
            (Some(0), "0%", 1.0, &[Cmd::Volume(100)]),
            (Some(100), "100%", 0.0, &[Cmd::Volume(0)]),
            (Some(37), "37%", 0.5, &[Cmd::Volume(50)]),
            (None, "—", 0.5, &[]),
            (None, "—", 1.0, &[]),
        ];
        let mut bad = Vec::new();
        for (volume, text, along, expected) in cases {
            let p = Playback { volume, ..joga(HOST, true) };
            let texts = volume_texts(&p);
            expect!(bad, texts == [text], "volume {volume:?}: the volume row says {texts:?}, expected [{text:?}]");
            // One point inside either end, so the click is on the rail and not beside it.
            let mut actual = click_card_at(&p, &format!("slider left of {text}"), |shapes| {
                volume_rail(shapes, text).map(|rail| egui::pos2(rail.left() + 1.0 + along * (rail.width() - 2.0), rail.center().y))
            });
            // The press and the release are two frames on the same spot.
            actual.dedup();
            expect!(bad, actual == expected, "volume {volume:?}, click {along} along the rail: {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn the_cards_mute_button_shows_the_volume_state_and_is_off_when_the_volume_cannot_be_set() {
        let cases: [(Option<u8>, &str, &[Cmd]); 4] = [
            (Some(64), "🔊", &[Cmd::ToggleMute]),
            (Some(1), "🔊", &[Cmd::ToggleMute]),
            (Some(0), "🔇", &[Cmd::ToggleMute]),
            (None, "🔊", &[]),
        ];
        let mut bad = Vec::new();
        for (volume, label, expected) in cases {
            let actual = click_card(&Playback { volume, ..joga(HOST, true) }, label);
            expect!(bad, actual == expected, "volume {volume:?}, button {label}: {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    // -----------------------------------------------------------------------------------------
    // Pure rules.

    #[test]
    fn a_volume_key_moves_the_volume_by_5_and_stays_within_0_and_100() {
        assert_eq!(VOLUME_STEP, 5);
        let cases = [
            (0, true, 5),
            (0, false, 0),
            (3, true, 8),
            (3, false, 0),
            (4, false, 0),
            (5, true, 10),
            (5, false, 0),
            (6, false, 1),
            (64, true, 69),
            (64, false, 59),
            (94, true, 99),
            (95, true, 100),
            (95, false, 90),
            (96, true, 100),
            (98, true, 100),
            (98, false, 93),
            (100, true, 100),
            (100, false, 95),
            // No player reports more than 100; up from there still ends at 100.
            (255, true, 100),
        ];
        let mut bad = Vec::new();
        for (volume, up, expected) in cases {
            let actual = volume_step(volume, up);
            expect!(bad, actual == expected, "volume_step({volume}, {up}) = {actual}, expected {expected}");
        }
        finish(bad);
    }

    #[test]
    fn the_label_is_the_title_then_the_artists_and_the_title_alone_without_them() {
        let cases = [
            ("a song by two", "Jóga", "Björk, Guest Two", "Jóga — Björk, Guest Two"),
            ("no artists", "Jóga", "", "Jóga"),
            ("a dash in the title", "Live — Part 2", "Solo", "Live — Part 2 — Solo"),
        ];
        let mut bad = Vec::new();
        for (case, title, by, expected) in cases {
            // The album ("Homogenic") and the player's name are no part of the label.
            let actual = label(&Playback { title: title.into(), by: by.into(), ..joga(HOST, false) });
            expect!(bad, actual == expected, "{case}: label({title:?} by {by:?}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn playr_takes_over_only_when_its_source_changes_to_a_non_empty_one() {
        let cases = [
            ("nothing, then a link", "", "https://youtu.be/a1", true),
            ("one link, then another", "https://youtu.be/a1", "https://youtu.be/b2", true),
            ("the same link stays", "https://youtu.be/a1", "https://youtu.be/a1", false),
            ("playr stops", "https://youtu.be/a1", "", false),
            ("nothing stays nothing", "", "", false),
            ("a link differing only in case is another source", "C:\\Music\\a.mp3", "C:\\Music\\A.mp3", true),
        ];
        let mut bad = Vec::new();
        for (case, before, now, expected) in cases {
            let actual = playr_took_over(before, now);
            expect!(bad, actual == expected, "{case}: playr_took_over({before:?}, {now:?}) = {actual}, expected {expected}");
        }
        finish(bad);
    }

    #[test]
    fn playr_resumes_when_it_starts_playing_again_but_not_at_a_new_sources_first_start() {
        // (case, was playing, plays now, new source not played yet, resumed)
        let cases: [(&str, bool, bool, bool, bool); 7] = [
            ("unpaused", false, true, false, true),
            ("was playing already", true, true, false, false),
            ("does not play now", false, false, false, false),
            ("the new source's first start", false, true, true, false),
            ("paused", true, false, false, false),
            ("still loading the new source", false, false, true, false),
            ("playing on, the flag left over", true, true, true, false),
        ];
        let mut bad = Vec::new();
        for (case, was, now, unplayed, expected) in cases {
            let actual = playr_resumed(was, now, unplayed);
            expect!(bad, actual == expected, "{case}: playr_resumed({was}, {now}, {unplayed}) = {actual}, expected {expected}");
        }
        finish(bad);
    }

    fn at(playing: bool, progress_ms: u64, duration_ms: u64) -> Playback {
        Playback { playing, progress_ms, duration_ms, ..joga(HOST, playing) }
    }

    #[test]
    fn the_shown_position_moves_on_only_while_playing_and_never_past_the_end() {
        let cases: [(&str, Playback, Duration, f64); 6] = [
            ("playing, 1.5 s after the read", at(true, 61_000, 238_000), Duration::from_millis(1500), 62.5),
            ("paused, 1.5 s after the read", at(false, 61_000, 238_000), Duration::from_millis(1500), 61.0),
            ("playing, right at the read", at(true, 61_000, 238_000), Duration::ZERO, 61.0),
            ("playing past the end", at(true, 237_500, 238_000), Duration::from_secs(2), 238.0),
            ("nothing long, playing", at(true, 0, 0), Duration::from_secs(1), 0.0),
            // The sum would overflow a u64; it saturates and is then cut to the duration.
            ("at the end of the u64 range", at(true, u64::MAX - 1, u64::MAX), Duration::from_secs(5), u64::MAX as f64 / 1000.0),
        ];
        let mut bad = Vec::new();
        for (case, p, elapsed, expected) in cases {
            let actual = position_at(&p, elapsed);
            expect!(bad, actual == expected, "{case}: position_at({p:?}, {elapsed:?}) = {actual}, expected {expected}");
        }
        finish(bad);
    }

    #[test]
    fn spotify_is_read_again_half_a_second_after_the_song_ends_at_most_every_5_s_and_less_often_when_idle() {
        let ms = Duration::from_millis;
        let cases: [(&str, Option<Playback>, Duration); 11] = [
            ("playing, far from the end", Some(at(true, 61_000, 238_000)), ms(5000)),
            ("playing, 4.5 s left: 5 s", Some(at(true, 233_500, 238_000)), ms(5000)),
            ("playing, 4.499 s left", Some(at(true, 233_501, 238_000)), ms(4999)),
            ("playing, 3 s left", Some(at(true, 235_000, 238_000)), ms(3500)),
            ("playing, 0.501 s left", Some(at(true, 237_499, 238_000)), ms(1001)),
            ("playing, 0.5 s left: 1 s", Some(at(true, 237_500, 238_000)), ms(1000)),
            ("playing, 0.1 s left: no sooner than 1 s", Some(at(true, 237_900, 238_000)), ms(1000)),
            ("playing, read past the end", Some(at(true, 240_000, 238_000)), ms(1000)),
            ("paused near the end", Some(at(false, 237_900, 238_000)), ms(10_000)),
            ("paused far from the end", Some(at(false, 1_000, 238_000)), ms(10_000)),
            ("nothing plays here", None, ms(30_000)),
        ];
        let mut bad = Vec::new();
        for (case, p, expected) in cases {
            let actual = next_check(p.as_ref());
            expect!(bad, actual == expected, "{case}: next_check = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn a_stop_is_told_by_how_it_went_and_not_at_all_when_nothing_played() {
        let cases: [(&str, Result<Stopped, String>, Option<String>); 4] = [
            ("paused", Ok(Stopped::Paused), Some(PAUSED.into())),
            ("closed", Ok(Stopped::Closed), Some(CLOSED.into())),
            ("nothing played here", Ok(Stopped::NotPlaying), None),
            ("refused", Err(PREMIUM_NEEDED.into()), Some(format!("Could not stop the Spotify app: {PREMIUM_NEEDED}"))),
        ];
        let mut bad = Vec::new();
        for (case, result, expected) in cases {
            let actual = stop_note(&result);
            expect!(bad, actual == expected, "{case}: stop_note({result:?}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn this_computer_is_a_player_named_like_one_of_its_names_ignoring_case_and_spaces() {
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let cases: [(&str, &str, Vec<String>, bool); 11] = [
            ("exactly the computer name", HOST, names(&[HOST]), true),
            ("in lower case", "playr-test-pc", names(&[HOST]), true),
            ("spaces around both", " PLAYR-TEST-PC ", names(&["playr-test-pc\t"]), true),
            ("the second name (the DNS name)", "playr-test-pc15.corp.example", names(&["PLAYR-TEST-PC15", "PLAYR-TEST-PC15.corp.example"]), true),
            ("an empty name is passed over for the next", "Office-PC", names(&["", "office-pc"]), true),
            ("a name that only begins like it", "PLAYR-TEST-PC2", names(&[HOST]), false),
            ("a browser player", "Web Player (Chrome)", names(&[HOST]), false),
            ("another computer", "KITCHEN-PC", names(&[HOST, "PLAYR-TEST-PC.lan"]), false),
            ("an unnamed player and an empty name", "", names(&[""]), false),
            ("a blank player and a blank name", "  ", names(&[" "]), false),
            ("no names at all", HOST, names(&[]), false),
        ];
        let mut bad = Vec::new();
        for (case, device, names, expected) in cases {
            let actual = is_this_computer(device, &names);
            expect!(bad, actual == expected, "{case}: is_this_computer({device:?}, {names:?}) = {actual}, expected {expected}");
        }
        finish(bad);
    }

    #[test]
    fn a_player_answer_gives_the_player_the_song_its_artists_or_show_album_and_progress() {
        let p = |device: &str, playing: bool, progress_ms: u64, duration_ms: u64, title: &str, by: &str, album: &str| Playback {
            id: String::new(),
            device: device.into(),
            playing,
            progress_ms,
            duration_ms,
            title: title.into(),
            by: by.into(),
            album: album.into(),
            volume: None,
        };
        let cases: [(&str, serde_json::Value, Playback); 8] = [
            ("a song by two, playing", serde_json::from_str(&player_answer(HOST, true, PROGRESS)).unwrap(), joga(HOST, true)),
            (
                "an episode: its show, no album",
                json!({ "device": { "id": "kit-9", "name": "Kitchen speaker" }, "is_playing": false, "progress_ms": 1_234_567, "item": { "name": "Ep 7", "duration_ms": 3_600_000, "show": { "name": "The Show" } } }),
                Playback { id: "kit-9".into(), ..p("Kitchen speaker", false, 1_234_567, 3_600_000, "Ep 7", "The Show", "") },
            ),
            (
                "no artists listed: the show",
                json!({ "device": { "name": "D3" }, "is_playing": true, "progress_ms": 7, "item": { "name": "Ep 8", "duration_ms": 900, "artists": [], "show": { "name": "Show B" } } }),
                p("D3", true, 7, 900, "Ep 8", "Show B", ""),
            ),
            (
                "an artist without a name is left out",
                json!({ "device": { "name": "D4" }, "is_playing": true, "progress_ms": 12, "item": { "name": "Song C", "duration_ms": 345, "artists": [{ "id": "y" }, { "name": "Third" }], "album": { "name": "Album C" } } }),
                p("D4", true, 12, 345, "Song C", "Third", "Album C"),
            ),
            (
                "no player, artists, show or album",
                json!({ "is_playing": true, "progress_ms": 21, "item": { "name": "Lone", "duration_ms": 4321 } }),
                p("", true, 21, 4321, "Lone", "", ""),
            ),
            (
                "progress past the end is cut to the duration",
                json!({ "device": { "name": "D6" }, "is_playing": true, "progress_ms": 250_000, "item": { "name": "Song E", "duration_ms": 238_000 } }),
                p("D6", true, 238_000, 238_000, "Song E", "", ""),
            ),
            ("neither playing nor progress stated", json!({ "device": { "name": "D7" }, "item": { "name": "Song F", "duration_ms": 5555 } }), p("D7", false, 0, 5555, "Song F", "", "")),
            (
                "a duration of zero cuts the progress to zero",
                json!({ "device": { "name": "D8" }, "is_playing": true, "progress_ms": 5_000, "item": { "name": "Song G", "duration_ms": 0 } }),
                p("D8", true, 0, 0, "Song G", "", ""),
            ),
        ];
        let mut bad = Vec::new();
        for (case, answer, expected) in cases {
            let actual = parse_playback(&answer.to_string());
            expect!(bad, actual.as_ref() == Some(&expected), "{case}: parse_playback({answer}) = {actual:?}, expected Some({expected:?})");
        }
        finish(bad);
    }

    #[test]
    fn what_plays_here_is_a_computer_player_named_like_this_one() {
        let names = vec![HOST.to_string(), "PLAYR-TEST-PC.corp.example".to_string()];
        let without_type = json!({ "device": { "id": DEVICE_ID, "name": HOST }, "is_playing": true, "progress_ms": PROGRESS, "item": { "name": "Jóga", "duration_ms": DURATION, "artists": [{ "name": "Björk" }, { "name": "Guest Two" }], "album": { "name": "Homogenic" } } }).to_string();
        let cases: [(&str, String, Option<Playback>); 9] = [
            ("this computer", player_answer_of(HOST, "Computer", true, PROGRESS, false), Some(joga(HOST, true))),
            ("type in capitals, paused", player_answer_of(HOST, "COMPUTER", false, PROGRESS, false), Some(joga(HOST, false))),
            (
                "named by the DNS name in lower case",
                player_answer_of("playr-test-pc.corp.example", "computer", true, PROGRESS, false),
                Some(joga("playr-test-pc.corp.example", true)),
            ),
            ("a phone named like this computer", player_answer_of(HOST, "Smartphone", true, PROGRESS, false), None),
            ("a speaker named like this computer", player_answer_of(HOST, "Speaker", true, PROGRESS, false), None),
            ("no type", without_type, None),
            ("another computer", player_answer_of("KITCHEN-PC", "Computer", true, PROGRESS, false), None),
            ("a browser player", player_answer_of("Web Player (Chrome)", "Computer", true, PROGRESS, false), None),
            ("nothing loaded on this computer", json!({ "device": { "name": HOST, "type": "Computer" }, "is_playing": false, "item": null }).to_string(), None),
        ];
        let mut bad = Vec::new();
        for (case, answer, expected) in cases {
            let actual = parse_playback_here(&answer, &names);
            expect!(bad, actual == expected, "{case}: parse_playback_here({answer}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn a_player_answer_without_a_named_item_or_not_json_is_none() {
        let cases: [(&str, String); 8] = [
            ("no item", json!({ "device": { "name": HOST }, "is_playing": true }).to_string()),
            ("item null (an advert)", json!({ "device": { "name": HOST }, "is_playing": true, "item": null, "currently_playing_type": "ad" }).to_string()),
            ("item not an object", json!({ "device": { "name": HOST }, "item": "Jóga" }).to_string()),
            ("an item without a name", json!({ "item": { "duration_ms": 1000, "artists": [{ "name": "Fifth" }] } }).to_string()),
            ("an item with an empty name", json!({ "item": { "name": "", "duration_ms": 1000 } }).to_string()),
            ("nothing", "{}".to_string()),
            ("not JSON", "<html>Bad gateway</html>".to_string()),
            ("empty", String::new()),
        ];
        let mut bad = Vec::new();
        for (case, answer) in cases {
            let actual = parse_playback(&answer);
            expect!(bad, actual.is_none(), "{case}: parse_playback({answer:?}) = {actual:?}, expected None");
        }
        finish(bad);
    }

    // -----------------------------------------------------------------------------------------
    // spotify_app against the fake Web API.

    #[test]
    fn what_plays_here_is_read_only_from_this_computers_app() {
        const TEST: &str = "here::what_plays_here_is_read_only_from_this_computers_app";
        if child_writes(|| shown(spotify_app::playback_here())) {
            return;
        }
        let cases: [(&str, Scene, ReadHere); 7] = [
            ("the app here plays", PLAYING_HERE, Ok(Some(joga(HOST, true)))),
            ("the app here, named in lower case with spaces", Scene { device: Some(" playr-test-pc "), ..PAUSED_HERE }, Ok(Some(joga(" playr-test-pc ", false)))),
            ("a browser player plays", Scene { device: Some("Web Player (Chrome)"), ..PLAYING_HERE }, Ok(None)),
            ("another computer plays", Scene { device: Some("KITCHEN-PC"), ..PLAYING_HERE }, Ok(None)),
            ("a phone named like this computer plays", Scene { kind: "Smartphone", ..PLAYING_HERE }, Ok(None)),
            ("nothing loaded (204)", NOTHING, Ok(None)),
            ("refused", READ_REFUSED, Err(REFUSED_500.into())),
        ];
        let mut bad = Vec::new();
        for (i, (case, scene, expected)) in cases.into_iter().enumerate() {
            let server = spotify(scene, None);
            let dir = signed_in_dir(&format!("playback_{i}"));
            let actual = run_child(TEST, &dir, &server, &[]);
            let log = server.log();
            expect!(bad, actual == shown(&expected), "{case}: playback_here = {actual}, expected {expected:?}");
            expect!(bad, log == [get(PLAYER)], "{case}: requests {log:?}");
        }
        finish(bad);
    }

    #[cfg(windows)]
    #[test]
    fn a_15_character_computer_name_also_knows_the_player_by_the_dns_host_name() {
        const TEST: &str = "here::a_15_character_computer_name_also_knows_the_player_by_the_dns_host_name";
        if child_writes(|| shown(spotify_app::playback_here())) {
            return;
        }
        let dns: &'static str = Box::leak(super::playing::dns_host_name().into_boxed_str());
        let cases = [("cut to 15", "PLAYR-TEST-PC15", Some(joga(dns, true))), ("14 characters: only the computer name", "PLAYR-TEST-P14", None)];
        let mut bad = Vec::new();
        for (i, (case, computer, expected)) in cases.into_iter().enumerate() {
            assert!(!dns.eq_ignore_ascii_case(computer), "the machine's DNS name is the test's computer name");
            let server = spotify(Scene { device: Some(dns), ..PLAYING_HERE }, None);
            let dir = signed_in_dir(&format!("playback_dns_{i}"));
            let actual = run_child(TEST, &dir, &server, &[("COMPUTERNAME", computer)]);
            let wanted = shown(Ok::<_, String>(expected));
            expect!(bad, actual == wanted, "{case}: playback_here = {actual}, expected {wanted}");
        }
        finish(bad);
    }

    #[test]
    fn a_command_for_one_player_carries_its_id_escaped_and_a_seek_the_position_in_milliseconds() {
        const TEST: &str = "here::a_command_for_one_player_carries_its_id_escaped_and_a_seek_the_position_in_milliseconds";
        if child_writes(|| {
            shown((
                spotify_app::control_on(Control::Previous, Some(DEVICE_ID)),
                spotify_app::control_on(Control::Resume, None),
                spotify_app::control_on(Control::Next, Some("")),
                spotify_app::seek(83_250, Some(DEVICE_ID)),
                spotify_app::seek(4_000, Some("")),
                spotify_app::seek(0, None),
            ))
        }) {
            return;
        }
        let server = Server::start(|req, _| if req.path.ends_with("position_ms=0") { (404, String::new()) } else { (204, String::new()) });
        let dir = signed_in_dir("on_device");

        let actual = run_child(TEST, &dir, &server, &[]);

        assert_eq!(actual, shown((ok(), ok(), ok(), ok(), ok(), err(NOT_READY))));
        assert_eq!(
            server.log(),
            [
                post(&format!("/v1/me/player/previous?{ON_DEVICE}")),
                put(PLAY),
                post("/v1/me/player/next"),
                put(&format!("{SEEK}?position_ms=83250&{ON_DEVICE}")),
                put(&format!("{SEEK}?position_ms=4000")),
                put(&format!("{SEEK}?position_ms=0")),
            ]
        );
    }

    /// In the child: the [`Playback`] named by `PLAYR_TEST_PLAYBACK` = `<id>|<playing>`.
    fn playback_from_env() -> Playback {
        let spec = std::env::var("PLAYR_TEST_PLAYBACK").unwrap();
        let (id, playing) = spec.split_once('|').unwrap();
        Playback { id: id.into(), ..joga(HOST, playing == "true") }
    }

    #[test]
    fn stopping_the_app_playr_did_not_start_pauses_its_player_unless_it_is_paused_already() {
        const TEST: &str = "here::stopping_the_app_playr_did_not_start_pauses_its_player_unless_it_is_paused_already";
        if child_writes(|| shown((spotify_app::started_by_playr(), spotify_app::stop_app(&playback_from_env()), spotify_app::started_by_playr()))) {
            return;
        }
        let cases: [(&str, &str, Answer, StopResult, Log); 5] = [
            ("playing, pause taken", "dev+77|true", (204, ""), Ok(Stopped::Paused), vec![put(PAUSE_HERE)]),
            ("playing, pause refused: premium", "dev+77|true", (403, PREMIUM_REFUSAL), Err(PREMIUM_NEEDED.into()), vec![put(PAUSE_HERE)]),
            ("playing, pause refused: no active player", "dev+77|true", (404, ""), Err(NOT_READY.into()), vec![put(PAUSE_HERE)]),
            ("playing on a player without an id", "|true", (204, ""), Ok(Stopped::Paused), vec![put(PAUSE)]),
            ("paused already: no pause sent", "dev+77|false", (403, PREMIUM_REFUSAL), Ok(Stopped::Paused), vec![]),
        ];
        let mut bad = Vec::new();
        for (i, (case, playback, pause, expected, expected_log)) in cases.into_iter().enumerate() {
            let server = spotify(Scene { pause, ..PLAYING_HERE }, None);
            let dir = signed_in_dir(&format!("stop_app_{i}"));
            let actual = run_child(TEST, &dir, &server, &[("PLAYR_TEST_PLAYBACK", playback)]);
            let wanted = shown((false, expected, false));
            let log = server.log();
            expect!(bad, actual == wanted, "{case}: (started before, stop_app, started after) = {actual}, expected {wanted}");
            expect!(bad, log == expected_log, "{case}: requests {log:?}, expected {expected_log:?}");
        }
        finish(bad);
    }

    #[test]
    fn stopping_if_playing_here_pauses_only_a_song_playing_on_this_computer() {
        const TEST: &str = "here::stopping_if_playing_here_pauses_only_a_song_playing_on_this_computer";
        if child_writes(|| shown(spotify_app::stop_if_playing_here())) {
            return;
        }
        let cases: [(&str, Scene, StopResult, Log); 7] = [
            ("playing here", PLAYING_HERE, Ok(Stopped::Paused), vec![get(PLAYER), put(PAUSE_HERE)]),
            ("a phone named like this computer plays", Scene { kind: "Smartphone", ..PLAYING_HERE }, Ok(Stopped::NotPlaying), vec![get(PLAYER)]),
            ("playing here, the pause refused", Scene { pause: (403, PREMIUM_REFUSAL), ..PLAYING_HERE }, Err(PREMIUM_NEEDED.into()), vec![get(PLAYER), put(PAUSE_HERE)]),
            ("paused here", PAUSED_HERE, Ok(Stopped::NotPlaying), vec![get(PLAYER)]),
            ("playing on another computer", Scene { device: Some("KITCHEN-PC"), ..PLAYING_HERE }, Ok(Stopped::NotPlaying), vec![get(PLAYER)]),
            ("nothing loaded", NOTHING, Ok(Stopped::NotPlaying), vec![get(PLAYER)]),
            ("the read refused", READ_REFUSED, Err(REFUSED_500.into()), vec![get(PLAYER)]),
        ];
        let mut bad = Vec::new();
        for (i, (case, scene, expected, expected_log)) in cases.into_iter().enumerate() {
            let server = spotify(scene, None);
            let dir = signed_in_dir(&format!("stop_if_here_{i}"));
            let actual = run_child(TEST, &dir, &server, &[]);
            let log = server.log();
            expect!(bad, actual == shown(&expected), "{case}: stop_if_playing_here = {actual}, expected {expected:?}");
            expect!(bad, log == expected_log, "{case}: requests {log:?}, expected {expected_log:?}");
        }
        finish(bad);
    }

    // -----------------------------------------------------------------------------------------
    // The Remote, ticked as the app's frames tick it.

    type Card = Option<(String, bool)>;
    /// Per step: the notes said (each with whether the card was gone in that frame) and the
    /// card at the step's end.
    type Steps = Vec<(Vec<(String, bool)>, Card)>;

    fn card(remote: &Remote) -> Card {
        remote.shown().map(|(p, _)| (p.title.clone(), p.playing))
    }

    /// Ticks `remote` with what playr plays every 20 ms for `window`; returns the notes said.
    fn tick_for(remote: &mut Remote, ctx: &egui::Context, (source, playing, active): (&str, bool, bool), window: Duration) -> Vec<(String, bool)> {
        let started = Instant::now();
        let mut said = Vec::new();
        while started.elapsed() < window {
            if let Some(note) = remote.tick(ctx, source, playing, active) {
                said.push((note, remote.shown().is_none()));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        said
    }

    /// Runs each (source, playr playing, active) step for [`STEP`] on a fresh Remote.
    fn drive(steps: &[(String, bool, bool)]) -> Steps {
        let ctx = egui::Context::default();
        let mut remote = Remote::default();
        steps
            .iter()
            .map(|(source, playing, active)| {
                let said = tick_for(&mut remote, &ctx, (source, *playing, *active), STEP);
                (said, card(&remote))
            })
            .collect()
    }

    /// playr plays `source` (Native on).
    const fn plays(source: &str) -> (&str, bool, bool) {
        (source, true, true)
    }

    /// playr holds `source` paused, or stopped with `""` (Native on).
    const fn halted(source: &str) -> (&str, bool, bool) {
        (source, false, true)
    }

    /// Native off or signed out while playr plays `source`.
    const fn off(source: &str) -> (&str, bool, bool) {
        (source, true, false)
    }

    fn step(notes: &[(&str, bool)], card: Option<(&str, bool)>) -> (Vec<(String, bool)>, Card) {
        (notes.iter().map(|(n, gone)| (n.to_string(), *gone)).collect(), card.map(|(t, p)| (t.to_string(), p)))
    }

    const ON: Option<(&str, bool)> = Some(("Jóga", true));
    const OFF: Option<(&str, bool)> = Some(("Jóga", false));

    #[test]
    fn playr_playing_something_new_stops_the_spotify_app_only_when_it_plays_here() {
        const TEST: &str = "here::playr_playing_something_new_stops_the_spotify_app_only_when_it_plays_here";
        if child_writes(|| {
            let steps: Vec<(String, bool, bool)> = serde_json::from_str(&std::env::var("PLAYR_TEST_STEPS").unwrap()).unwrap();
            shown(drive(&steps))
        }) {
            return;
        }
        let premium = format!("Could not stop the Spotify app: {PREMIUM_NEEDED}");
        let not_ready = format!("Could not stop the Spotify app: {NOT_READY}");
        let unread = format!("Could not stop the Spotify app: {REFUSED_500}");
        let paused_log = vec![get(PLAYER), get(PLAYER), put(PAUSE_HERE), get(PLAYER)];
        let two_reads = vec![get(PLAYER), get(PLAYER)];
        // The first read, the stop's check, and the read every finished stop asks for.
        let checked_only = vec![get(PLAYER); 3];
        let a_b = vec![plays("a"), plays("b")];
        type Case<'a> = (&'a str, Scene, Vec<(&'a str, bool, bool)>, Steps, Log);
        let cases: Vec<Case> = vec![
            ("the first frame never counts", PLAYING_HERE, vec![plays("a")], vec![step(&[], ON)], vec![get(PLAYER)]),
            (
                "playr resumes what it had paused: paused",
                PLAYING_HERE,
                vec![plays("a"), halted("a"), plays("a")],
                vec![step(&[], ON), step(&[], ON), step(&[(PAUSED, false)], OFF)],
                paused_log.clone(),
            ),
            (
                "a new source starting to play right after its stop does not stop again",
                PLAYING_HERE,
                vec![plays("a"), halted("b"), plays("b")],
                vec![step(&[], ON), step(&[(PAUSED, false)], OFF), step(&[], OFF)],
                paused_log.clone(),
            ),
            (
                "a new source loading over many frames, then playing, does not stop again",
                PLAYING_HERE,
                vec![plays("a"), halted("b"), halted("b"), plays("b")],
                vec![step(&[], ON), step(&[(PAUSED, false)], OFF), step(&[], OFF), step(&[], OFF)],
                paused_log.clone(),
            ),
            (
                "the new source played, paused and played again: checked again",
                PLAYING_HERE,
                vec![plays("a"), halted("b"), plays("b"), halted("b"), plays("b")],
                vec![step(&[], ON), step(&[(PAUSED, false)], OFF), step(&[], OFF), step(&[], OFF), step(&[], OFF)],
                [paused_log.clone(), vec![get(PLAYER), get(PLAYER)]].concat(),
            ),
            ("playr resumes while nothing plays here", PAUSED_HERE, vec![plays("a"), halted("a"), plays("a")], vec![step(&[], OFF); 3], checked_only.clone()),
            ("a, then b, while the app here plays: paused", PLAYING_HERE, a_b.clone(), vec![step(&[], ON), step(&[(PAUSED, false)], OFF)], paused_log.clone()),
            (
                "the app here named in lower case with spaces",
                Scene { device: Some(" playr-test-pc "), ..PLAYING_HERE },
                a_b.clone(),
                vec![step(&[], ON), step(&[(PAUSED, false)], OFF)],
                paused_log.clone(),
            ),
            (
                "playr stopping never counts, the next pick does",
                PLAYING_HERE,
                vec![plays("a"), halted(""), plays("b")],
                vec![step(&[], ON), step(&[], ON), step(&[(PAUSED, false)], OFF)],
                paused_log.clone(),
            ),
            ("nothing played by playr before the pick", PLAYING_HERE, vec![halted(""), plays("b")], vec![step(&[], ON), step(&[(PAUSED, false)], OFF)], paused_log.clone()),
            ("a pick that has not started playing yet", PLAYING_HERE, vec![plays("a"), halted("b")], vec![step(&[], ON), step(&[(PAUSED, false)], OFF)], paused_log.clone()),
            ("a browser player plays", Scene { device: Some("Web Player (Chrome)"), ..PLAYING_HERE }, a_b.clone(), vec![step(&[], None), step(&[], None)], checked_only.clone()),
            ("another computer plays", Scene { device: Some("KITCHEN-PC"), ..PLAYING_HERE }, a_b.clone(), vec![step(&[], None), step(&[], None)], checked_only.clone()),
            ("a phone named like this computer plays", Scene { kind: "Smartphone", ..PLAYING_HERE }, a_b.clone(), vec![step(&[], None), step(&[], None)], checked_only.clone()),
            ("the app here is paused", PAUSED_HERE, a_b.clone(), vec![step(&[], OFF), step(&[], OFF)], checked_only.clone()),
            ("nothing loaded", NOTHING, a_b.clone(), vec![step(&[], None), step(&[], None)], checked_only.clone()),
            (
                "the pause refused: premium",
                Scene { pause: (403, PREMIUM_REFUSAL), ..PLAYING_HERE },
                a_b.clone(),
                vec![step(&[], ON), step(&[(premium.as_str(), false)], ON)],
                paused_log.clone(),
            ),
            (
                "the pause refused: no active player",
                Scene { pause: (404, ""), ..PLAYING_HERE },
                a_b.clone(),
                vec![step(&[], ON), step(&[(not_ready.as_str(), false)], ON)],
                paused_log.clone(),
            ),
            ("the read refused", READ_REFUSED, a_b.clone(), vec![step(&[], None), step(&[(unread.as_str(), true)], None)], checked_only.clone()),
            ("Native off or signed out", PLAYING_HERE, vec![off("a"), off("b")], vec![step(&[], None), step(&[], None)], vec![]),
            ("turned off after showing, then a pick", PLAYING_HERE, vec![plays("a"), off("b")], vec![step(&[], ON), step(&[], None)], vec![get(PLAYER)]),
            (
                "turned off and on again with the same source",
                PLAYING_HERE,
                vec![plays("a"), off("a"), plays("a")],
                vec![step(&[], ON), step(&[], None), step(&[], ON)],
                two_reads.clone(),
            ),
        ];
        let mut bad = Vec::new();
        for (i, (case, scene, steps, expected, expected_log)) in cases.into_iter().enumerate() {
            let server = spotify(scene, None);
            let dir = signed_in_dir(&format!("remote_switch_{i}"));
            let steps_json = serde_json::to_string(&steps).unwrap();
            let actual = run_child(TEST, &dir, &server, &[("PLAYR_TEST_STEPS", &steps_json)]);
            let log = server.log();
            expect!(bad, actual == shown(&expected), "{case}: per step (notes, card) = {actual}\n  expected {}", shown(&expected));
            expect!(bad, log == expected_log, "{case}: requests {log:?}, expected {expected_log:?}");
        }
        finish(bad);
    }

    #[test]
    fn picks_in_quick_succession_stop_the_app_once() {
        const TEST: &str = "here::picks_in_quick_succession_stop_the_app_once";
        if child_writes(|| {
            let ctx = egui::Context::default();
            let mut remote = Remote::default();
            tick_for(&mut remote, &ctx, plays("a"), STEP);
            let mut said = Vec::new();
            for source in ["b", "c", "d"] {
                said.extend(remote.tick(&ctx, source, true, true).map(|n| (n, false)));
            }
            said.extend(tick_for(&mut remote, &ctx, plays("d"), STEP));
            shown((said, card(&remote)))
        }) {
            return;
        }
        let server = spotify(PLAYING_HERE, None);
        let dir = signed_in_dir("remote_quick");

        let actual = run_child(TEST, &dir, &server, &[]);

        let log = server.log();
        let pauses = log.iter().filter(|r| **r == put(PAUSE_HERE)).count();
        assert_eq!(actual, shown(step(&[(PAUSED, false)], OFF)), "(notes, card)");
        assert_eq!(pauses, 1, "{log:?}");
    }

    #[test]
    fn spotify_is_read_again_by_the_rule_of_what_plays() {
        const TEST: &str = "here::spotify_is_read_again_by_the_rule_of_what_plays";
        if child_writes(|| {
            let window = Duration::from_millis(std::env::var("PLAYR_TEST_WINDOW").unwrap().parse().unwrap());
            let mut remote = Remote::default();
            tick_for(&mut remote, &egui::Context::default(), halted(""), window);
            shown(card(&remote))
        }) {
            return;
        }
        // There is no clock to hold, so the bounds only lean on what a slow machine cannot do:
        // read sooner than the rule allows. 0.5 s left: one read at most every 1 s; in 3 s that
        // is the first read and one or two more, never four.
        let ending = Scene { progress_ms: DURATION - 500, ..PLAYING_HERE };
        let cases: [(&str, Scene, u64, Reads, Card); 5] = [
            ("playing, 0.5 s left: not again within 0.6 s", ending, 600, (1, 1), step(&[], ON).1),
            ("playing, 0.5 s left: again every 1 s", ending, 3000, (2, 3), step(&[], ON).1),
            ("playing far from the end: not again within 3 s", PLAYING_HERE, 3000, (1, 1), step(&[], ON).1),
            ("paused near the end: not again within 3 s", Scene { playing: false, ..ending }, 3000, (1, 1), step(&[], OFF).1),
            ("nothing loaded: not again within 3 s", NOTHING, 3000, (1, 1), None),
        ];
        let mut bad = Vec::new();
        for (i, (case, scene, window, (least, most), expected)) in cases.into_iter().enumerate() {
            let server = spotify(scene, None);
            let dir = signed_in_dir(&format!("remote_cadence_{i}"));
            let actual = run_child(TEST, &dir, &server, &[("PLAYR_TEST_WINDOW", &window.to_string())]);
            let log = server.log();
            let reads = log.len();
            expect!(bad, actual == shown(&expected), "{case}: card {actual}, expected {expected:?}");
            expect!(bad, log.iter().all(|r| *r == get(PLAYER)), "{case}: requests {log:?}, expected only reads");
            expect!(bad, (least..=most).contains(&reads), "{case}: {reads} reads, expected {least} to {most}");
        }
        finish(bad);
    }

    /// (case, scene, command, at once: (playing, moving, position for a seek), notes, after
    /// the re-read: (playing, position for a seek), requests after the first read)
    type CommandCase = (&'static str, Scene, Cmd, (bool, bool, String), Vec<(String, bool)>, (bool, String), Vec<(String, String)>);

    fn command_cases() -> Vec<CommandCase> {
        let none = || "-".to_string();
        let seek_to = |ms: u64| put(&format!("{SEEK}?position_ms={ms}&{ON_DEVICE}"));
        vec![
            ("⏯ while playing pauses at once", PLAYING_HERE, Cmd::PlayPause, (false, false, none()), vec![], (false, none()), vec![put(PAUSE_HERE), get(PLAYER)]),
            ("⏯ while paused plays at once", PAUSED_HERE, Cmd::PlayPause, (true, true, none()), vec![], (true, none()), vec![put(&format!("{PLAY}?{ON_DEVICE}")), get(PLAYER)]),
            ("seek", PAUSED_HERE, Cmd::Seek(83.25), (false, false, "83.25".into()), vec![], (false, "83.25".into()), vec![seek_to(83_250), get(PLAYER)]),
            ("seek before the start", PAUSED_HERE, Cmd::Seek(-3.0), (false, false, "0.00".into()), vec![], (false, "0.00".into()), vec![seek_to(0), get(PLAYER)]),
            ("seek to the very end", PAUSED_HERE, Cmd::Seek(238.0), (false, false, "238.00".into()), vec![], (false, "238.00".into()), vec![seek_to(DURATION), get(PLAYER)]),
            ("seek past the end stops at the end", PAUSED_HERE, Cmd::Seek(500.5), (false, false, "238.00".into()), vec![], (false, "238.00".into()), vec![seek_to(DURATION), get(PLAYER)]),
            ("⏮", PLAYING_HERE, Cmd::Previous, (true, true, none()), vec![], (true, none()), vec![post(&format!("/v1/me/player/previous?{ON_DEVICE}")), get(PLAYER)]),
            ("⏭", PLAYING_HERE, Cmd::Next, (true, true, none()), vec![], (true, none()), vec![post(&format!("/v1/me/player/next?{ON_DEVICE}")), get(PLAYER)]),
            ("⏹ pauses the app playr did not start", PLAYING_HERE, Cmd::Stop, (true, true, none()), vec![(PAUSED.into(), false)], (false, none()), vec![put(PAUSE_HERE), get(PLAYER)]),
            ("⏹ on a paused card sends no pause", PAUSED_HERE, Cmd::Stop, (false, false, none()), vec![(PAUSED.into(), false)], (false, none()), vec![get(PLAYER)]),
        ]
    }

    #[test]
    fn with_no_card_the_buttons_do_nothing() {
        const TEST: &str = "here::with_no_card_the_buttons_do_nothing";
        if child_writes(|| {
            let ctx = egui::Context::default();
            let mut remote = Remote::default();
            tick_for(&mut remote, &ctx, halted(""), STEP);
            for cmd in [Cmd::Previous, Cmd::PlayPause, Cmd::Next, Cmd::Seek(12.5), Cmd::Stop, Cmd::ToggleMute] {
                remote.command(&ctx, cmd);
            }
            let said = tick_for(&mut remote, &ctx, halted(""), STEP);
            shown((said, card(&remote)))
        }) {
            return;
        }
        let server = spotify(NOTHING, None);
        let dir = signed_in_dir("remote_no_card");

        let actual = run_child(TEST, &dir, &server, &[]);

        assert_eq!(actual, shown(step(&[], None)), "(notes, card)");
        assert_eq!(server.log(), [get(PLAYER)]);
    }

    #[test]
    fn the_cards_buttons_show_their_effect_at_once_and_ask_spotify() {
        const TEST: &str = "here::the_cards_buttons_show_their_effect_at_once_and_ask_spotify";
        if is_child() {
            let i: usize = std::env::var("PLAYR_TEST_CASE").unwrap().parse().unwrap();
            let cmd = command_cases()[i].2;
            child_writes(|| {
                let ctx = egui::Context::default();
                let mut remote = Remote::default();
                tick_for(&mut remote, &ctx, halted(""), STEP);
                let pos = |remote: &Remote| if matches!(cmd, Cmd::Seek(_)) { format!("{:.2}", remote.shown().unwrap().1) } else { "-".into() };
                remote.command(&ctx, cmd);
                let (playing, first) = remote.shown().map(|(p, at)| (p.playing, at)).unwrap();
                let at_once_pos = pos(&remote);
                // No tick in between, so the shown card only moves by the clock.
                std::thread::sleep(Duration::from_millis(300));
                let moving = remote.shown().unwrap().1 != first;
                let said = tick_for(&mut remote, &ctx, halted(""), Duration::from_millis(2000));
                let after = (remote.shown().unwrap().0.playing, pos(&remote));
                shown(((playing, moving, at_once_pos), said, after))
            });
            return;
        }
        let mut bad = Vec::new();
        for (i, (case, scene, _, at_once, said, after, requests)) in command_cases().into_iter().enumerate() {
            let server = spotify(scene, None);
            let dir = signed_in_dir(&format!("remote_command_{i}"));
            let actual = run_child(TEST, &dir, &server, &[("PLAYR_TEST_CASE", &i.to_string())]);
            let expected = shown((at_once, said, after));
            let mut expected_log = vec![get(PLAYER)];
            expected_log.extend(requests);
            let log = server.log();
            expect!(bad, actual == expected, "{case}: (at once, notes, after) = {actual}, expected {expected}");
            expect!(bad, log == expected_log, "{case}: requests {log:?}, expected {expected_log:?}");
        }
        finish(bad);
    }

    /// The child's side of [`reads_wait_for_each_other_and_for_a_stop`]: what the Remote is put
    /// through, by `PLAYR_TEST_SCRIPT`.
    fn run_script(script: &str) -> String {
        let ctx = egui::Context::default();
        let mut remote = Remote::default();
        let mut said = Vec::new();
        match script {
            "check_soon" | "no check_soon" => {
                said.extend(tick_for(&mut remote, &ctx, plays("a"), STEP));
                if script == "check_soon" {
                    remote.check_soon();
                }
                said.extend(tick_for(&mut remote, &ctx, plays("a"), STEP));
            }
            "check_soon, then a pick in the same frame" => {
                said.extend(tick_for(&mut remote, &ctx, plays("a"), STEP));
                remote.check_soon();
                said.extend(tick_for(&mut remote, &ctx, plays("b"), STEP));
            }
            "ticking through a slow read" => said.extend(tick_for(&mut remote, &ctx, plays("a"), STEP)),
            "pick b, it plays, pause it, Spotify starts here, unpause b" => {
                for step in [plays("a"), halted("b"), plays("b"), halted("b")] {
                    said.extend(tick_for(&mut remote, &ctx, step, STEP));
                }
                said.push((format!("{:?}", spotify_app::control_on(Control::Resume, Some(DEVICE_ID))), false));
                said.extend(tick_for(&mut remote, &ctx, plays("b"), STEP));
            }
            "a pick while the first read is under way" => {
                said.extend(remote.tick(&ctx, "a", true, true).map(|n| (n, false)));
                said.extend(tick_for(&mut remote, &ctx, plays("b"), Duration::from_millis(3000)));
            }
            other => panic!("unknown script {other}"),
        }
        shown((said, card(&remote)))
    }

    #[test]
    fn reads_wait_for_each_other_and_for_a_stop() {
        const TEST: &str = "here::reads_wait_for_each_other_and_for_a_stop";
        if child_writes(|| run_script(&std::env::var("PLAYR_TEST_SCRIPT").unwrap())) {
            return;
        }
        let paused_log = vec![get(PLAYER), get(PLAYER), put(PAUSE_HERE), get(PLAYER)];
        let cases: [(&str, Scene, Step, Log); 5] = [
            // Paused here: the next read would be 10 s away.
            ("check_soon", PAUSED_HERE, step(&[], OFF), vec![get(PLAYER), get(PLAYER)]),
            ("no check_soon", PAUSED_HERE, step(&[], OFF), vec![get(PLAYER)]),
            // The pause takes 0.4 s; no read may start while the stop runs, though one is due.
            ("check_soon, then a pick in the same frame", Scene { pause_delay_ms: 400, ..PLAYING_HERE }, step(&[(PAUSED, false)], OFF), paused_log.clone()),
            ("ticking through a slow read", Scene { read_delay_ms: 400, ..PLAYING_HERE }, step(&[], ON), vec![get(PLAYER)]),
            // The first read (0.6 s) still says "playing" when it lands, after the pause: it is
            // dropped, so no card shows at the note and the read after the stop has the last word.
            ("a pick while the first read is under way", Scene { read_delay_ms: 600, ..PLAYING_HERE }, step(&[(PAUSED, true)], OFF), paused_log.clone()),
        ];
        let mut bad = Vec::new();
        for (i, (script, scene, expected, expected_log)) in cases.into_iter().enumerate() {
            let server = spotify(scene, None);
            let dir = signed_in_dir(&format!("remote_script_{i}"));
            let actual = run_child(TEST, &dir, &server, &[("PLAYR_TEST_SCRIPT", script)]);
            let log = server.log();
            expect!(bad, actual == shown(&expected), "{script}: (notes, card) = {actual}, expected {}", shown(&expected));
            expect!(bad, log == expected_log, "{script}: requests {log:?}, expected {expected_log:?}");
        }
        finish(bad);
    }

    #[test]
    fn unpausing_playr_soon_after_a_pick_stops_spotify_again() {
        const TEST: &str = "here::unpausing_playr_soon_after_a_pick_stops_spotify_again";
        const SCRIPT: &str = "pick b, it plays, pause it, Spotify starts here, unpause b";
        if child_writes(|| run_script(SCRIPT)) {
            return;
        }
        let server = spotify(PLAYING_HERE, None);
        let dir = signed_in_dir("remote_resume_soon");

        let actual = run_child(TEST, &dir, &server, &[("PLAYR_TEST_SCRIPT", SCRIPT)]);

        // The pick's stop, the user's resume of Spotify ("Ok(())" marks it), the unpause's stop.
        assert_eq!(actual, shown(step(&[(PAUSED, false), ("Ok(())", false), (PAUSED, false)], OFF)), "(notes, card)");
        assert_eq!(
            server.log(),
            [get(PLAYER), get(PLAYER), put(PAUSE_HERE), get(PLAYER), put(&format!("{PLAY}?{ON_DEVICE}")), get(PLAYER), put(PAUSE_HERE), get(PLAYER)]
        );
    }

    #[test]
    fn the_spotify_windows_line_is_the_title_with_its_artists_and_whether_it_plays() {
        const TEST: &str = "here::the_spotify_windows_line_is_the_title_with_its_artists_and_whether_it_plays";
        if child_writes(|| {
            let mut remote = Remote::default();
            tick_for(&mut remote, &egui::Context::default(), halted(""), STEP);
            shown(remote.summary())
        }) {
            return;
        }
        let cases: [(&str, Scene, Line); 3] = [
            ("a song by two, playing", PLAYING_HERE, Some(("Jóga — Björk, Guest Two", true))),
            ("a song without artists, paused: the title alone", Scene { bare: true, ..PAUSED_HERE }, Some(("Jóga", false))),
            ("nothing here", NOTHING, None),
        ];
        let mut bad = Vec::new();
        for (i, (case, scene, expected)) in cases.into_iter().enumerate() {
            let server = spotify(scene, None);
            let dir = signed_in_dir(&format!("remote_summary_{i}"));
            let actual = run_child(TEST, &dir, &server, &[]);
            let wanted = shown(expected.map(|(t, p)| (t.to_string(), p)));
            expect!(bad, actual == wanted, "{case}: summary = {actual}, expected {wanted}");
        }
        finish(bad);
    }

    // -----------------------------------------------------------------------------------------
    // The app playr started: a batch file stands in for it. It loops, adding a line to
    // `alive.txt` about every second, so its death shows as the file no longer growing; it
    // ends on its own after a minute (or at `quit.txt`) should a test fail to close it.

    #[cfg(windows)]
    fn looping_app(dir: &Path) -> PathBuf {
        let app = dir.join("looping-spotify.bat");
        std::fs::write(
            &app,
            "@echo off\r\necho started>\"%~dp0started.txt\"\r\nset n=0\r\n:loop\r\nif exist \"%~dp0quit.txt\" exit /b 0\r\nset /a n+=1\r\n\
             if %n% gtr 60 exit /b 0\r\necho tick>>\"%~dp0alive.txt\"\r\nping -n 2 127.0.0.1 >nul\r\ngoto loop\r\n",
        )
        .unwrap();
        app
    }

    #[cfg(windows)]
    fn alive_lines() -> usize {
        std::fs::read_to_string(test_dir().join("alive.txt")).map_or(0, |t| t.lines().count())
    }

    /// Whether the stand-in adds a line within 5 s.
    #[cfg(windows)]
    fn stand_in_runs() -> bool {
        let (before, started) = (alive_lines(), Instant::now());
        while started.elapsed() < Duration::from_secs(5) {
            if alive_lines() > before {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    /// Whether the stand-in adds no line for 2.5 s (it adds one about every second).
    #[cfg(windows)]
    fn stand_in_ended() -> bool {
        let before = alive_lines();
        std::thread::sleep(Duration::from_millis(2500));
        alive_lines() == before
    }

    /// Starts the stand-in through `play`, as a pick with no app running does.
    #[cfg(windows)]
    fn play_starting_the_app(dir: &Path, app: &Path, scene: Scene, test: &str, name: &str) -> (String, Vec<(String, String)>) {
        let server = spotify(scene, Some(dir.join("started.txt")));
        let actual = run_child(test, dir, &server, &[(spotify_app::APP_ENV, app.to_str().unwrap())]);
        std::fs::write(dir.join("quit.txt"), name).unwrap();
        let log = server.log().into_iter().filter(|r| *r != get(DEVICES)).collect();
        (actual, log)
    }

    #[cfg(windows)]
    #[test]
    fn a_pick_in_playr_closes_the_spotify_app_playr_had_started() {
        const TEST: &str = "here::a_pick_in_playr_closes_the_spotify_app_playr_had_started";
        if child_writes(|| {
            let played = play_track();
            let started = spotify_app::started_by_playr();
            let running = stand_in_runs();
            let ctx = egui::Context::default();
            let mut remote = Remote::default();
            let first = tick_for(&mut remote, &ctx, plays("a"), STEP);
            let card_before = card(&remote);
            let switch = tick_for(&mut remote, &ctx, plays("b"), STEP);
            shown((played, started, running, first, card_before, switch, card(&remote), spotify_app::started_by_playr(), stand_in_ended()))
        }) {
            return;
        }
        let dir = signed_in_dir("remote_closes");
        let app = looping_app(&dir);

        let (actual, log) = play_starting_the_app(&dir, &app, Scene { gone_when_paused: true, ..PLAYING_HERE }, TEST, "remote_closes");

        let no_notes: Vec<(String, bool)> = vec![];
        let expected = shown((ok(), true, true, no_notes, step(&[], ON).1, step(&[(CLOSED, true)], None).0, None::<(String, bool)>, false, true));
        assert_eq!(actual, expected, "(play, started by playr, stand-in running, notes on a, card, notes on b, card, started by playr, stand-in ended)");
        assert_eq!(log, [put(PLAY_ON_APP), get(PLAYER), get(PLAYER), put(PAUSE_HERE), get(PLAYER)]);
    }

    #[cfg(windows)]
    #[test]
    fn stopping_the_app_playr_started_closes_it_even_when_the_pause_is_refused_and_only_once() {
        const TEST: &str = "here::stopping_the_app_playr_started_closes_it_even_when_the_pause_is_refused_and_only_once";
        if child_writes(|| {
            let played = play_track();
            let started = spotify_app::started_by_playr();
            let running = stand_in_runs();
            let first = spotify_app::stop_app(&joga(HOST, true));
            let after_first = spotify_app::started_by_playr();
            let ended = stand_in_ended();
            shown((played, started, running, first, after_first, ended, spotify_app::stop_app(&joga(HOST, true))))
        }) {
            return;
        }
        let dir = signed_in_dir("stop_app_closes");
        let app = looping_app(&dir);

        let (actual, log) = play_starting_the_app(&dir, &app, Scene { pause: (404, ""), ..PLAYING_HERE }, TEST, "stop_app_closes");

        let expected = shown((ok(), true, true, Ok::<_, String>(Stopped::Closed), false, true, Err::<Stopped, _>(NOT_READY.to_string())));
        assert_eq!(actual, expected, "(play, started by playr, running, first stop, started after, ended, second stop)");
        assert_eq!(log, [put(PLAY_ON_APP), put(PAUSE_HERE), put(PAUSE_HERE)]);
    }

    /// A stand-in that leaves `started.txt` and ends at once, as a Spotify quit from its tray.
    #[cfg(windows)]
    fn short_lived_app(dir: &Path) -> PathBuf {
        let app = dir.join("short-lived-spotify.bat");
        std::fs::write(&app, "@echo off\r\necho started>\"%~dp0started.txt\"\r\n").unwrap();
        app
    }

    #[cfg(windows)]
    #[test]
    fn an_app_playr_started_that_has_ended_is_no_longer_playrs_and_a_stop_only_pauses() {
        const TEST: &str = "here::an_app_playr_started_that_has_ended_is_no_longer_playrs_and_a_stop_only_pauses";
        if child_writes(|| {
            let played = play_track();
            // The stand-in is a two-line batch file; it has long ended by then.
            std::thread::sleep(Duration::from_millis(1500));
            if std::env::var("PLAYR_TEST_ASK_FIRST").is_ok() {
                let started = spotify_app::started_by_playr();
                shown((played, started, spotify_app::stop_app(&joga(HOST, true))))
            } else {
                let stopped = spotify_app::stop_app(&joga(HOST, true));
                shown((played, stopped, spotify_app::started_by_playr()))
            }
        }) {
            return;
        }
        let cases: [(&str, bool, String); 2] = [
            ("stopped first", false, shown((ok(), Ok::<_, String>(Stopped::Paused), false))),
            ("asked first", true, shown((ok(), false, Ok::<_, String>(Stopped::Paused)))),
        ];
        let mut bad = Vec::new();
        for (i, (case, ask_first, expected)) in cases.into_iter().enumerate() {
            let dir = signed_in_dir(&format!("app_ended_{i}"));
            let app = short_lived_app(&dir);
            let server = spotify(PLAYING_HERE, Some(dir.join("started.txt")));
            let env: Vec<(&str, &str)> = if ask_first { vec![("PLAYR_TEST_ASK_FIRST", "1")] } else { vec![] };
            let mut all_env = vec![(spotify_app::APP_ENV, app.to_str().unwrap())];
            all_env.extend(env);
            let actual = run_child(TEST, &dir, &server, &all_env);
            let log: Log = server.log().into_iter().filter(|r| *r != get(DEVICES)).collect();
            expect!(bad, actual == expected, "{case}: {actual}, expected {expected}");
            expect!(bad, log == [put(PLAY_ON_APP), put(PAUSE_HERE)], "{case}: requests {log:?}");
        }
        finish(bad);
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
