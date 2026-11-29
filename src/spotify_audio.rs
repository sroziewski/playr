//! Spotify's own audio, for Premium accounts, through librespot (an unofficial Spotify client
//! library; Spotify may refuse it at any time). Songs in Spotify lists carry their
//! `spotify:track:<id>` address ([`crate::spotify`] puts it in the entry's `audio`); once signed
//! in, the player streams that track from Spotify and only falls back to finding it on YouTube
//! when that fails.
//!
//! Only sign-in, the track's file and its key come from librespot: the decrypted Ogg Vorbis (or
//! MP3) file is handed to playr's own demuxer, so decoding, output, seeking and speed work as
//! for any other file.
//!
//! Signing in is Spotify's browser login (OAuth with PKCE) under the client id of Spotify's
//! desktop app, as librespot itself does; the reusable credentials Spotify hands back are kept
//! in `spotify/credentials.json` in playr's data folder, so the browser is needed only once.
//!
//! Windows only: librespot's TLS is either the system's (SChannel on Windows) or C code
//! (OpenSSL, ring) everywhere else. Other systems get the same functions, reporting
//! [`SignIn::Unavailable`], and keep playing songs from YouTube.

use std::io::{self, Read, Seek, SeekFrom};

use symphonia::core::io::MediaSource;

/// `PLAYR_SPOTIFY_PROXY=http://host:port` sends all of Spotify's traffic through that proxy;
/// tests point it at a local listener that closes each connection (connecting then fails at
/// once and offline; a closed port does not, as Windows retries a refused connect for seconds).
pub const PROXY_ENV: &str = "PLAYR_SPOTIFY_PROXY";
/// `PLAYR_SPOTIFY_LOGIN_PORT=<port>` makes the sign-in wait for Spotify's redirect on that port
/// and not open the browser; for tests.
pub const LOGIN_PORT_ENV: &str = "PLAYR_SPOTIFY_LOGIN_PORT";

pub const NOT_PREMIUM: &str = "Spotify Premium is needed for Spotify's own sound";
/// Spotify stopped handing song keys to librespot-based players for most accounts ("these
/// devices are being phased out"); without the key a song cannot be decrypted.
pub const KEYS_REFUSED: &str = "Spotify no longer lets players like playr decrypt songs on this account";
/// How long a refused key keeps songs on YouTube before Spotify is asked again.
pub const KEYS_RECHECK: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Whether a key refusal recorded at `written` (unix seconds) still stands at `now`. A
/// timestamp in the future (the clock was moved back) does not: Spotify is asked again.
pub fn keys_refusal_stands(written: u64, now: u64) -> bool {
    now >= written && now - written < KEYS_RECHECK.as_secs()
}

/// Whether a failed key request is Spotify saying no (its "audio key error" answer, which
/// librespot reports as unavailable), as opposed to a timeout or a dropped connection, which
/// may pass and must not keep songs off Spotify for a day.
pub fn key_refusal(unavailable: bool, message: &str) -> bool {
    unavailable && message.contains("audio key error")
}

/// The Spotify window's line about where signed-in songs play from.
pub fn sound_line(user: &str, keys_refused: bool, cooling_down: bool) -> String {
    let who = if user.is_empty() { String::new() } else { format!(" as {user}") };
    if keys_refused {
        format!("{KEYS_REFUSED}, so songs play from YouTube (signed in{who}).")
    } else if cooling_down {
        format!("Spotify can't be reached; songs play from YouTube for a few minutes (signed in{who}).")
    } else {
        format!("Songs play from Spotify (signed in{who}).")
    }
}

/// `spotify:track:<22 base-62 characters>`.
pub fn is_track_uri(s: &str) -> bool {
    s.strip_prefix("spotify:track:").is_some_and(|id| id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignIn {
    SignedOut,
    /// The browser login is open; it ends when Spotify redirects back, on
    /// [`cancel_sign_in`], or after [`SIGN_IN_DEADLINE`].
    Waiting,
    SignedIn { user: String },
    Failed(String),
    /// Not on this system (see the module notes).
    Unavailable,
}

pub const SIGN_IN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(300);

/// Signed in, and Spotify was not found unreachable in the last few minutes: what decides
/// whether a song is tried on Spotify first (and so whether YouTube is looked up in advance).
pub fn usable() -> bool {
    // Nor may Spotify have refused this account its song keys lately (see `keys_refused`).
    signed_in() && !imp::cooling_down() && !imp::keys_refused()
}

pub fn signed_in() -> bool {
    matches!(state(), SignIn::SignedIn { .. })
}

pub use imp::{cancel_sign_in, cooling_down, keys_refused, open, sign_in, sign_out, state};

/// Whether a failed connect means Spotify turned these credentials or this account down (so
/// they are forgotten), with the reason to show; `None` when the failure may pass. librespot
/// reports every login failure as permission denied, "try another access point" included
/// (when its servers keep answering that), so only the reasons below count.
pub fn refusal(permission_denied: bool, message: &str) -> Option<String> {
    if !permission_denied {
        None
    } else if message.contains("Premium account required") {
        Some(NOT_PREMIUM.into())
    } else if message.contains("Bad credentials") || message.contains("Could not validate credentials") {
        Some(format!("it refused the sign-in ({message})"))
    } else {
        None
    }
}

/// The account type Spotify reports just after connecting; anything but Premium is refused.
/// An account whose type never arrived is let through (a track then fails on its own).
pub fn account_refusal(kind: Option<&str>) -> Option<&'static str> {
    kind.filter(|k| *k != "premium").map(|_| NOT_PREMIUM)
}

/// A reader with its first `skip` bytes cut off.
pub struct Skipped<R> {
    inner: R,
    skip: u64,
    len: u64,
}

impl<R: Read + Seek> Skipped<R> {
    pub fn new(mut inner: R, skip: u64, len: u64) -> io::Result<Self> {
        if len < skip {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "file shorter than its header"));
        }
        inner.seek(SeekFrom::Start(skip))?;
        Ok(Self { inner, skip, len: len - skip })
    }
}

impl<R: Read> Read for Skipped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl<R: Seek> Seek for Skipped<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let to = match pos {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => (self.inner.stream_position()? - self.skip).checked_add_signed(d),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?
        .checked_add(self.skip)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek past any possible end"))?;
        Ok(self.inner.seek(SeekFrom::Start(to))?.saturating_sub(self.skip))
    }
}

impl<R: Read + Seek + Send + Sync> MediaSource for Skipped<R> {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

#[cfg(not(windows))]
mod imp {
    use std::sync::atomic::AtomicBool;

    use super::SignIn;
    use crate::demux::Demuxer;

    const WHY: &str = "Spotify's own sound is available on Windows only";

    pub fn state() -> SignIn {
        SignIn::Unavailable
    }

    pub fn sign_in() -> Result<String, String> {
        Err(WHY.into())
    }

    pub fn cancel_sign_in() {}

    pub fn sign_out() {}

    pub fn cooling_down() -> bool {
        false
    }

    pub fn keys_refused() -> bool {
        false
    }

    pub fn open(_uri: &str, _abort: &AtomicBool) -> Result<Box<dyn Demuxer>, String> {
        Err(WHY.into())
    }
}

#[cfg(windows)]
mod imp {
    use std::future::Future;
    use std::io::Write;
    use std::net::TcpStream;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use librespot_audio::{AudioDecrypt, AudioFile};
    use librespot_core::audio_key::AudioKey;
    use librespot_core::authentication::Credentials;
    use librespot_core::cache::Cache;
    use librespot_core::{Session, SessionConfig, SpotifyId, SpotifyUri};
    use librespot_metadata::audio::{AudioFileFormat, AudioFiles, AudioItem};

    use super::{
        KEYS_REFUSED, LOGIN_PORT_ENV, PROXY_ENV, SIGN_IN_DEADLINE, SignIn, Skipped, account_refusal, is_track_uri, key_refusal,
        keys_refusal_stands, refusal,
    };
    use crate::demux::{Demuxer, SymDemuxer};

    /// Spotify's desktop client, the one librespot signs in as; its login accepts a redirect
    /// to any local port.
    const CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";
    const REDIRECT_PORT: u16 = 5588;
    /// librespot's own list; a session for this client id is refused without the full set.
    const SCOPES: &[&str] = &[
        "app-remote-control",
        "playlist-modify",
        "playlist-modify-private",
        "playlist-modify-public",
        "playlist-read",
        "playlist-read-collaborative",
        "playlist-read-private",
        "streaming",
        "ugc-image-upload",
        "user-follow-modify",
        "user-follow-read",
        "user-library-modify",
        "user-library-read",
        "user-modify",
        "user-modify-playback-state",
        "user-modify-private",
        "user-personalized",
        "user-read-birthdate",
        "user-read-currently-playing",
        "user-read-email",
        "user-read-play-history",
        "user-read-playback-position",
        "user-read-playback-state",
        "user-read-private",
        "user-read-recently-played",
        "user-top-read",
    ];
    /// Spotify's Ogg files start with its own packet (normalisation data) that is not Vorbis;
    /// the real stream begins after it.
    const OGG_HEADER_END: u64 = 0xa7;
    /// Best first.
    const FORMATS: [AudioFileFormat; 7] = [
        AudioFileFormat::OGG_VORBIS_320,
        AudioFileFormat::MP3_320,
        AudioFileFormat::MP3_256,
        AudioFileFormat::OGG_VORBIS_160,
        AudioFileFormat::MP3_160,
        AudioFileFormat::OGG_VORBIS_96,
        AudioFileFormat::MP3_96,
    ];
    const OPEN_TIMEOUT: Duration = Duration::from_secs(25);
    /// After Spotify could not be reached, songs go straight to YouTube for this long instead
    /// of each waiting for its own failed connect.
    const COOL_DOWN: Duration = Duration::from_secs(180);
    /// The account type arrives in a packet shortly after the connect itself.
    const ACCOUNT_TYPE_WAIT: Duration = Duration::from_secs(5);

    struct Engine {
        rt: tokio::runtime::Runtime,
        session: Mutex<Option<Session>>,
    }

    static ENGINE: OnceLock<Result<Engine, String>> = OnceLock::new();
    static STATE: Mutex<Option<SignIn>> = Mutex::new(None);
    static WAITING: AtomicBool = AtomicBool::new(false);
    static CANCELLED: AtomicBool = AtomicBool::new(false);
    /// Which sign-in the deadline timer belongs to, so it never cancels a later one.
    static ATTEMPT: AtomicU64 = AtomicU64::new(0);
    static UNREACHABLE_AT: Mutex<Option<Instant>> = Mutex::new(None);
    /// When Spotify last refused a song key (unix seconds), as kept in [`KEYS_MARKER`]; the
    /// outer `None` means the file was not read yet.
    static KEYS_REFUSED_AT: Mutex<Option<Option<u64>>> = Mutex::new(None);
    const KEYS_MARKER: &str = "keys-refused";

    fn engine() -> Result<&'static Engine, String> {
        ENGINE
            .get_or_init(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("spotify")
                    .enable_all()
                    .build()
                    .map(|rt| Engine { rt, session: Mutex::new(None) })
                    .map_err(|e| format!("cannot start the network thread ({e})"))
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn dir() -> Option<PathBuf> {
        crate::youtube::data_dir().map(|d| d.join("spotify"))
    }

    fn cache() -> Option<Cache> {
        Cache::new(dir(), None, None, None).ok()
    }

    fn saved() -> Option<Credentials> {
        cache()?.credentials()
    }

    fn forget_saved() {
        if let Some(dir) = dir() {
            let _ = std::fs::remove_file(dir.join("credentials.json"));
        }
    }

    fn now_unix() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
    }

    /// Spotify refused this account a song key within [`super::KEYS_RECHECK`]; kept on disk so a
    /// restart does not try (and wait for) Spotify again on every song.
    pub fn keys_refused() -> bool {
        let mut at = KEYS_REFUSED_AT.lock().unwrap();
        let written = *at.get_or_insert_with(|| {
            let text = std::fs::read_to_string(dir()?.join(KEYS_MARKER)).ok()?;
            text.trim().parse().ok()
        });
        written.is_some_and(|w| keys_refusal_stands(w, now_unix()))
    }

    fn set_keys_refused(refused: bool) {
        let now = now_unix();
        *KEYS_REFUSED_AT.lock().unwrap() = Some(refused.then_some(now));
        if let Some(dir) = dir() {
            let file = dir.join(KEYS_MARKER);
            if refused {
                let _ = std::fs::create_dir_all(&dir);
                let _ = std::fs::write(file, now.to_string());
            } else {
                let _ = std::fs::remove_file(file);
            }
        }
    }

    pub fn state() -> SignIn {
        if WAITING.load(Ordering::SeqCst) {
            return SignIn::Waiting;
        }
        let mut state = STATE.lock().unwrap();
        state
            .get_or_insert_with(|| match saved() {
                Some(c) => SignIn::SignedIn { user: c.username.unwrap_or_default() },
                None => SignIn::SignedOut,
            })
            .clone()
    }

    fn set_state(s: SignIn) {
        *STATE.lock().unwrap() = Some(s);
    }

    /// Spotify was found unreachable in the last few minutes; songs go to YouTube meanwhile.
    pub fn cooling_down() -> bool {
        UNREACHABLE_AT.lock().unwrap().is_some_and(|at| at.elapsed() < COOL_DOWN)
    }

    fn login_port() -> (u16, bool) {
        match std::env::var(LOGIN_PORT_ENV).ok().and_then(|p| p.parse().ok()) {
            Some(port) => (port, false),
            None => (REDIRECT_PORT, true),
        }
    }

    enum Race<T> {
        Done(T),
        TimedOut,
        Stopped,
    }

    /// Runs `fut` on the Spotify runtime from a plain thread, giving up after `limit` or as
    /// soon as `abort` is set.
    fn race<T>(engine: &Engine, abort: &AtomicBool, limit: Duration, fut: impl Future<Output = T>) -> Race<T> {
        engine.rt.block_on(async {
            let stopped = async {
                while !abort.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            tokio::select! {
                r = tokio::time::timeout(limit, fut) => r.map_or(Race::TimedOut, Race::Done),
                () = stopped => Race::Stopped,
            }
        })
    }

    fn run<T>(engine: &Engine, abort: &AtomicBool, limit: Duration, fut: impl Future<Output = Result<T, String>>) -> Result<T, String> {
        match race(engine, abort, limit, fut) {
            Race::Done(r) => r,
            Race::TimedOut => Err("did not answer in time".into()),
            Race::Stopped => Err("stopped".into()),
        }
    }

    enum ConnectError {
        /// Spotify answered and said no: the saved sign-in is no good.
        Refused(String),
        /// Spotify could not be reached, or the wait was stopped.
        Other(String),
    }

    impl ConnectError {
        fn message(self) -> String {
            match self {
                ConnectError::Refused(m) | ConnectError::Other(m) => m,
            }
        }
    }

    /// `store`: let librespot save the reusable credentials it gets back (only on sign-in; a
    /// reconnect must not bring back credentials a sign-out deleted meanwhile).
    fn connect(engine: &Engine, credentials: Credentials, store: bool, abort: &AtomicBool) -> Result<Session, ConnectError> {
        let config = SessionConfig {
            proxy: std::env::var(PROXY_ENV).ok().and_then(|p| url::Url::parse(&p).ok()),
            ..SessionConfig::default()
        };
        let session = {
            let _context = engine.rt.enter();
            Session::new(config, cache())
        };
        match race(engine, abort, OPEN_TIMEOUT, session.connect(credentials, store)) {
            Race::Stopped => Err(ConnectError::Other("stopped".into())),
            Race::TimedOut => Err(ConnectError::Other("could not be reached in time".into())),
            Race::Done(Err(e)) => {
                let denied = e.kind == librespot_core::error::ErrorKind::PermissionDenied;
                match refusal(denied, &e.to_string()) {
                    Some(why) => Err(ConnectError::Refused(why)),
                    None => Err(ConnectError::Other(format!("could not connect ({e})"))),
                }
            }
            Race::Done(Ok(())) => {
                // librespot only logs a free account (playr's copy no longer exits), so the type
                // is checked here; it comes in a packet just after the connect.
                let until = Instant::now() + ACCOUNT_TYPE_WAIT;
                let kind = loop {
                    match session.get_user_attribute("type") {
                        Some(kind) => break Some(kind),
                        None if Instant::now() >= until || abort.load(Ordering::Relaxed) => break None,
                        None => std::thread::sleep(Duration::from_millis(50)),
                    }
                };
                if let Some(why) = account_refusal(kind.as_deref()) {
                    session.shutdown();
                    return Err(ConnectError::Refused(why.into()));
                }
                Ok(session)
            }
        }
    }

    /// Opens Spotify's login in the browser and waits (blocking) until it redirects back, then
    /// connects once so the reusable credentials are saved. A second call while the first
    /// still waits returns at once: the local redirect port is taken by the first.
    pub fn sign_in() -> Result<String, String> {
        if WAITING.swap(true, Ordering::SeqCst) {
            return Err("already waiting for the browser".into());
        }
        CANCELLED.store(false, Ordering::SeqCst);
        let attempt = ATTEMPT.fetch_add(1, Ordering::SeqCst) + 1;
        std::thread::spawn(move || {
            std::thread::sleep(SIGN_IN_DEADLINE);
            if ATTEMPT.load(Ordering::SeqCst) == attempt && WAITING.load(Ordering::SeqCst) {
                cancel_sign_in();
            }
        });
        let result = sign_in_inner();
        match &result {
            Ok(user) => {
                *UNREACHABLE_AT.lock().unwrap() = None;
                set_keys_refused(false);
                set_state(SignIn::SignedIn { user: user.clone() });
            }
            Err(e) => set_state(SignIn::Failed(e.clone())),
        }
        WAITING.store(false, Ordering::SeqCst);
        result
    }

    fn sign_in_inner() -> Result<String, String> {
        let page = "<!doctype html><meta charset=utf-8><title>playr</title>\
                    <body style=\"font-family:sans-serif;text-align:center;margin-top:20vh\">\
                    <h2>Signed in to Spotify</h2><p>You can close this tab and go back to playr.</p>";
        let (port, browser) = login_port();
        let redirect = format!("http://127.0.0.1:{port}/login");
        let mut builder = librespot_oauth::OAuthClientBuilder::new(CLIENT_ID, &redirect, SCOPES.to_vec()).with_custom_message(page);
        if browser {
            builder = builder.open_in_browser();
        }
        let client = builder
            .build()
            .map_err(|e| format!("sign-in could not start ({e})"))?;
        let token = client.get_access_token();
        if CANCELLED.load(Ordering::SeqCst) {
            return Err("sign-in cancelled".into());
        }
        let token = token.map_err(|e| format!("sign-in failed ({e})"))?;
        let engine = engine()?;
        let never = AtomicBool::new(false);
        let session = match connect(engine, Credentials::with_access_token(token.access_token), true, &never) {
            Ok(session) => session,
            Err(e) => {
                forget_saved();
                return Err(e.message());
            }
        };
        if CANCELLED.load(Ordering::SeqCst) {
            session.shutdown();
            forget_saved();
            return Err("sign-in cancelled".into());
        }
        let user = session.username();
        if let Some(old) = engine.session.lock().unwrap().replace(session) {
            old.shutdown();
        }
        Ok(user)
    }

    /// Ends a sign-in still waiting for the browser: the login's local listener only returns
    /// once something connects to it, so this connects and sends it an empty request.
    pub fn cancel_sign_in() {
        if !WAITING.load(Ordering::SeqCst) {
            return;
        }
        CANCELLED.store(true, Ordering::SeqCst);
        // `Waiting` is set before librespot starts listening, so a cancel right after it may
        // find nothing there yet: keep knocking until the sign-in has ended.
        let attempt = ATTEMPT.load(Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(10);
        while WAITING.load(Ordering::SeqCst) && ATTEMPT.load(Ordering::SeqCst) == attempt && Instant::now() < until {
            if let Ok(mut stream) = TcpStream::connect_timeout(&([127, 0, 0, 1], login_port().0).into(), Duration::from_millis(500)) {
                let _ = stream.write_all(b"GET /cancelled HTTP/1.1\r\n\r\n");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Forgets the saved credentials and drops the session.
    pub fn sign_out() {
        forget_saved();
        set_state(SignIn::SignedOut);
        *UNREACHABLE_AT.lock().unwrap() = None;
        set_keys_refused(false);
        let session = ENGINE.get().and_then(|e| e.as_ref().ok()).and_then(|e| e.session.lock().unwrap().take());
        if let Some(session) = session {
            session.shutdown();
        }
    }

    /// The live session, connecting with the saved credentials when there is none (or it
    /// broke). The lock is not held while connecting, so signing out never waits on it.
    fn session(engine: &Engine, abort: &AtomicBool) -> Result<Session, String> {
        if let Some(s) = engine.session.lock().unwrap().as_ref().filter(|s| !s.is_invalid()) {
            return Ok(s.clone());
        }
        let credentials = saved().ok_or("not signed in")?;
        match connect(engine, credentials, false, abort) {
            Ok(session) if saved().is_none() => {
                session.shutdown();
                Err("signed out".into())
            }
            Ok(session) => {
                *UNREACHABLE_AT.lock().unwrap() = None;
                if let Some(old) = engine.session.lock().unwrap().replace(session.clone()) {
                    old.shutdown();
                }
                Ok(session)
            }
            Err(ConnectError::Refused(why)) => {
                forget_saved();
                set_state(SignIn::Failed(why.clone()));
                Err(why)
            }
            Err(ConnectError::Other(why)) => {
                if !abort.load(Ordering::Relaxed) {
                    *UNREACHABLE_AT.lock().unwrap() = Some(Instant::now());
                }
                Err(why)
            }
        }
    }

    /// Opens a `spotify:track:` address as a seekable audio demuxer. Fails (for the caller to
    /// fall back) when not signed in, when the account cannot stream, when the track is not
    /// available in the account's country, or when `abort` is set while waiting.
    pub fn open(uri: &str, abort: &AtomicBool) -> Result<Box<dyn Demuxer>, String> {
        if !is_track_uri(uri) {
            return Err(format!("not a Spotify track: {uri}"));
        }
        let engine = engine()?;
        let session = session(engine, abort)?;
        let (file, key, format) = match run(engine, abort, OPEN_TIMEOUT, fetch(&session, uri)) {
            Ok(Ok(found)) => found,
            Ok(Err(KeyRefused(e))) => {
                // A sign-out while this was waiting already cleared the marker; keep it cleared.
                if saved().is_some() {
                    set_keys_refused(true);
                }
                return Err(format!("{KEYS_REFUSED} ({e})"));
            }
            Err(e) => {
                // A dropped connection shows up here first; the next track reconnects.
                if session.is_invalid() {
                    let mut slot = engine.session.lock().unwrap();
                    if slot.as_ref().is_some_and(|s| s.session_id() == session.session_id()) {
                        slot.take();
                    }
                }
                return Err(e);
            }
        };
        let controller = file.get_stream_loader_controller().map_err(|e| e.to_string())?;
        let len = controller.len() as u64;
        let skip = if AudioFiles::is_ogg_vorbis(format) { OGG_HEADER_END } else { 0 };
        let source = Skipped::new(AudioDecrypt::new(Some(key), file), skip, len).map_err(|e| format!("its file could not be read ({e})"))?;
        controller.set_stream_mode();
        let ext = if AudioFiles::is_ogg_vorbis(format) { "ogg" } else { "mp3" };
        let demux = SymDemuxer::open(Box::new(source), Some(ext), AudioFiles::mime_type(format))?;
        Ok(Box::new(demux))
    }

    struct KeyRefused(String);

    /// The track's file and its key; the key is asked for first, so a refused one costs no
    /// download (and no decoder trying to read encrypted bytes).
    async fn fetch(session: &Session, uri: &str) -> Result<Result<(AudioFile, AudioKey, AudioFileFormat), KeyRefused>, String> {
        let uri = SpotifyUri::from_uri(uri).map_err(|e| e.to_string())?;
        let mut item = AudioItem::get_file(session, uri).await.map_err(|e| format!("it has no such track ({e})"))?;
        if item.availability.is_ok() && item.files.is_empty() {
            // Relinked tracks: the same song under another id, for this country.
            for alt in item.alternatives.clone().map(|t| t.0).unwrap_or_default() {
                if let Ok(other) = AudioItem::get_file(session, alt).await
                    && other.availability.is_ok()
                    && !other.files.is_empty()
                {
                    item = other;
                    break;
                }
            }
        }
        if let Err(e) = &item.availability {
            return Err(format!("this song cannot be played on this account ({e})"));
        }
        let (format, file_id) = FORMATS
            .iter()
            .find_map(|f| item.files.get(f).map(|id| (*f, *id)))
            .ok_or("it offers this song in no format playr can play")?;
        let track = SpotifyId::try_from(&item.track_id).map_err(|e| e.to_string())?;
        let key = match session.audio_key().request(track, file_id).await {
            Ok(key) => key,
            Err(e) if key_refusal(e.kind == librespot_core::error::ErrorKind::Unavailable, &e.to_string()) => {
                return Ok(Err(KeyRefused(e.to_string())));
            }
            Err(e) => return Err(format!("its key did not come ({e})")),
        };
        let file = AudioFile::open(session, file_id, bytes_per_second(format)).await.map_err(|e| format!("it did not send the file ({e})"))?;
        Ok(Ok((file, key, format)))
    }

    fn bytes_per_second(format: AudioFileFormat) -> usize {
        let kbps = match format {
            AudioFileFormat::OGG_VORBIS_320 | AudioFileFormat::MP3_320 => 320,
            AudioFileFormat::MP3_256 => 256,
            AudioFileFormat::OGG_VORBIS_160 | AudioFileFormat::MP3_160 => 160,
            _ => 96,
        };
        kbps * 1000 / 8
    }
}
