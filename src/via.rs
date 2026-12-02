//! Playing "via" the user's own server: an SSH tunnel to it, opened with the system's `ssh`,
//! through which videos, streams and yt-dlp reach the internet from that server.
//!
//! While via is on nothing of that goes out directly: without a tunnel, opening fails.
//! Requests to the user's Spotify and Netflix accounts stay direct
//! (see [`crate::dash::agent_direct`]), as do addresses on this computer.

use std::io::Read;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::via_relay::{self, Relay};

/// `PLAYR_SSH=<program>` runs that instead of the `ssh` on the path.
pub const SSH_ENV: &str = "PLAYR_SSH";
const CONNECT_WAIT: Duration = Duration::from_secs(25);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// The private key file; only its path is kept, never its content.
    pub key: String,
    /// Whether what goes through the tunnel is sealed with AES as well (see [`crate::via_relay`]).
    pub encrypt: bool,
}

impl Server {
    /// What was typed into the window's fields, or what is wrong with it.
    pub fn from_fields(host: &str, port: &str, user: &str, key: &str, encrypt: bool) -> Result<Self, String> {
        let name = |value: &str, what: &str| -> Result<String, String> {
            let value = value.trim();
            // ssh would take a leading dash for an option.
            if value.is_empty() || value.starts_with('-') || value.contains(|c: char| c.is_whitespace() || c.is_control() || c == '@') {
                return Err(format!("enter a valid {what}"));
            }
            Ok(value.to_string())
        };
        let host = name(host, "host")?;
        let user = name(user, "user name")?;
        let port = port.trim().parse::<u16>().ok().filter(|p| *p > 0).ok_or("the port must be a number from 1 to 65535")?;
        let key = key.trim().trim_matches('"').to_string();
        if key.is_empty() || !Path::new(&key).is_file() {
            return Err("choose a private key file that exists".into());
        }
        Ok(Self { host, port, user, key, encrypt })
    }

    pub fn label(&self) -> String {
        format!("{}@{}:{}", self.user, self.host, self.port)
    }
}

/// A file's path as ssh reads it: `%` starts a placeholder there.
fn ssh_path(path: &str) -> String {
    let path = path.replace('%', "%%");
    if cfg!(windows) { path.replace('\\', "/") } else { path }
}

/// ssh splits an option's value at spaces. Quoted only then: the ssh of Git for Windows
/// misreads quotes in an argument without spaces ("invalid quotes").
fn quoted(path: &str) -> String {
    if path.contains(' ') { format!("\"{path}\"") } else { path.to_string() }
}

/// The ssh to run. The one of Windows before others on the path, which differ in how they
/// read arguments and key files.
fn ssh_program() -> std::ffi::OsString {
    if let Some(program) = std::env::var_os(SSH_ENV).filter(|p| !p.is_empty()) {
        return program;
    }
    if cfg!(windows)
        && let Some(root) = std::env::var_os("SystemRoot")
    {
        let own = Path::new(&root).join("System32").join("OpenSSH").join("ssh.exe");
        if own.is_file() {
            return own.into_os_string();
        }
    }
    "ssh".into()
}

/// The `ssh` arguments of a tunnel to `server` whose SOCKS end is `local_port`.
///
/// The remote command is `cat` on a pipe from playr, not `-N`: when playr goes away, however
/// it does, the pipe closes, `cat` ends, and no `ssh` is left behind. With encryption the
/// helper of [`crate::via_relay`] is run instead and ends the same way.
pub fn ssh_args(server: &Server, local_port: u16, known_hosts: &Path) -> Vec<String> {
    let option = |o: String| ["-o".to_string(), o];
    let mut args = vec!["-F".into(), "none".into(), "-T".into(), "-D".into(), format!("127.0.0.1:{local_port}")];
    args.extend(["-p".into(), server.port.to_string()]);
    for o in [
        // Not -i, which looks for the file as written and then reads `%` as a placeholder.
        format!("IdentityFile={}", quoted(&ssh_path(&server.key))),
        "BatchMode=yes".to_string(),
        "IdentitiesOnly=yes".into(),
        "ExitOnForwardFailure=yes".into(),
        "ConnectTimeout=15".into(),
        "ServerAliveInterval=15".into(),
        "ServerAliveCountMax=3".into(),
        // A server seen for the first time is remembered; one that changed later is refused.
        "StrictHostKeyChecking=accept-new".into(),
        format!("UserKnownHostsFile={}", quoted(&ssh_path(&known_hosts.to_string_lossy()))),
    ] {
        args.extend(option(o));
    }
    let command = if server.encrypt { via_relay::COMMAND } else { "cat" };
    args.extend(["--".into(), format!("{}@{}", server.user, server.host), command.into()]);
    args
}

/// Why ssh gave up, from what it printed.
pub fn ssh_failure(stderr: &str) -> String {
    // Its own reason may be "Permission denied", which is not a refused sign-in.
    if let Some(line) = stderr.lines().find(|l| l.starts_with("the server could not keep the key")) {
        return line.trim().to_string();
    }
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("permission denied") {
        return "the server refused the user name or key (a key with a passphrase does not work here)".into();
    }
    if lower.contains("host key verification failed") || lower.contains("identification has changed") {
        return "the server's identity has changed since it was first used, so playr did not connect".into();
    }
    if lower.contains("unprotected private key") || lower.contains("bad permissions") {
        return "the private key file can be read by other users, so ssh refused it".into();
    }
    if lower.contains("python3") && (lower.contains("not found") || lower.contains("unknown command")) {
        return "the server has no python3, which encrypting needs: install it there, or untick Encrypt".into();
    }
    let last = stderr.lines().rev().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("Warning: Permanently added"));
    last.unwrap_or("ssh stopped without saying why").to_string()
}

pub fn settings_path() -> Option<PathBuf> {
    crate::youtube::data_dir().map(|d| d.join("via.json"))
}

pub fn load(path: &Path) -> Option<Server> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let port = v.get("port").and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0)?;
    Some(Server { host: text("host")?, port, user: text("user")?, key: text("key")?, encrypt: v.get("encrypt").and_then(Value::as_bool).unwrap_or(true) })
}

pub fn save(path: &Path, server: &Server) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot save the server: {e}"))?;
    }
    let text = json!({ "host": server.host, "port": server.port, "user": server.user, "key": server.key, "encrypt": server.encrypt }).to_string();
    std::fs::write(path, text).map_err(|e| format!("cannot save the server: {e}"))
}

/// The optional cookies file for YouTube via the server, from what was typed: `None` when left
/// empty, an error when it holds no YouTube or Google cookies.
pub fn cookies_from_field(field: &str) -> Result<Option<PathBuf>, String> {
    let field = field.trim().trim_matches('"');
    if field.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(field);
    let jar = crate::cookies::load(&path)?;
    if jar.for_sites(&["youtube.com", "google.com"]).cookies.is_empty() {
        return Err("that cookies file has no YouTube or Google cookies".into());
    }
    Ok(Some(path))
}

/// Where the path of the cookies file is kept; its content is not.
pub fn cookies_setting_path() -> Option<PathBuf> {
    crate::youtube::data_dir().map(|d| d.join("via-cookies-path.txt"))
}

pub fn load_cookies_path(setting: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(setting).ok()?;
    let path = text.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

pub fn save_cookies_path(setting: &Path, cookies: Option<&Path>) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("cannot save the cookies file's place: {e}");
    match cookies {
        Some(path) => {
            if let Some(dir) = setting.parent() {
                std::fs::create_dir_all(dir).map_err(failed)?;
            }
            std::fs::write(setting, path.to_string_lossy().as_bytes()).map_err(failed)
        }
        None => match std::fs::remove_file(setting) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(failed(e)),
            _ => Ok(()),
        },
    }
}

/// The cookies YouTube gets while via is on. Only those set up for via: the general cookies
/// file would show the account signed in there from the server's address, unasked.
pub fn cookies() -> Option<PathBuf> {
    COOKIES.lock().unwrap().clone()
}

pub fn set_cookies(path: Option<PathBuf>) {
    *COOKIES.lock().unwrap() = path;
}

static COOKIES: Mutex<Option<PathBuf>> = Mutex::new(None);

struct Tunnel {
    server: Server,
    child: Child,
    /// Held open: its end is what ends the command on the server.
    _stdin: Option<ChildStdin>,
    relay: Option<Relay>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.relay = None;
    }
}

static ON: AtomicBool = AtomicBool::new(false);
/// The tunnel's local port: one for the whole run, so that clients made before a reconnect
/// work again after it.
static PORT: AtomicU16 = AtomicU16::new(0);
static SERVER: Mutex<Option<Server>> = Mutex::new(None);
static TUNNEL: Mutex<Option<Tunnel>> = Mutex::new(None);

pub fn is_on() -> bool {
    ON.load(Ordering::SeqCst)
}

pub fn server() -> Option<Server> {
    SERVER.lock().unwrap().clone()
}

fn free_port() -> Result<u16, String> {
    let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|l| l.local_addr());
    Ok(free.map_err(|e| format!("no free local port: {e}"))?.port())
}

fn pick_port() -> Result<(), String> {
    PORT.store(free_port()?, Ordering::SeqCst);
    Ok(())
}

/// Turns via on for `server`; the tunnel opens with the next [`ensure`].
pub fn turn_on(server: Server) -> Result<(), String> {
    if PORT.load(Ordering::SeqCst) == 0 {
        pick_port()?;
    }
    *SERVER.lock().unwrap() = Some(server);
    ON.store(true, Ordering::SeqCst);
    Ok(())
}

/// Turns via off and closes the tunnel.
pub fn turn_off() {
    ON.store(false, Ordering::SeqCst);
    std::thread::spawn(|| {
        let mut tunnel = TUNNEL.lock().unwrap();
        // Turned on again meanwhile: the tunnel is wanted.
        if !is_on() {
            *tunnel = None;
        }
    });
}

/// The way out right now: empty for direct, else the server. Results that hold only for the
/// place they were asked for from are kept under it.
pub fn route() -> String {
    if !is_on() {
        return String::new();
    }
    server().map(|s| s.label()).unwrap_or_default()
}

/// Whether the tunnel stands; `None` while it is being opened.
pub fn connected() -> Option<bool> {
    let mut tunnel = TUNNEL.try_lock().ok()?;
    Some(tunnel.as_mut().is_some_and(|t| matches!(t.child.try_wait(), Ok(None))))
}

/// Where traffic goes while via is on, for yt-dlp and the like.
pub fn proxy_url() -> Option<String> {
    is_on().then(|| format!("socks5h://127.0.0.1:{}", PORT.load(Ordering::SeqCst)))
}

/// The same for playr's own HTTP client.
pub fn proxy() -> Option<ureq::Proxy> {
    if !is_on() {
        return None;
    }
    let proxy = ureq::Proxy::builder(ureq::ProxyProtocol::Socks5h)
        .host("127.0.0.1")
        .port(PORT.load(Ordering::SeqCst))
        .no_proxy("localhost")
        .no_proxy(".localhost")
        // Not "127.*": that also matches names such as 127.0.0.1.example.org.
        .no_proxy("127.0.0.1")
        .no_proxy("[::1]");
    // Without a proxy the request would go out directly: better not at all.
    Some(proxy.build().expect("the address of the tunnel is well formed"))
}

/// Opens the tunnel, or reopens it when it broke; nothing to do while via is off.
pub fn ensure(abort: &AtomicBool) -> Result<(), String> {
    if !is_on() {
        return Ok(());
    }
    // Another caller may be connecting for a while; waiting for it can be cancelled.
    let mut tunnel = loop {
        match TUNNEL.try_lock() {
            Ok(tunnel) => break tunnel,
            Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) if abort.load(Ordering::Relaxed) || current_abort() => return Err("cancelled".into()),
            Err(std::sync::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    if !is_on() {
        return Ok(());
    }
    let wanted = server().ok_or("no server is set up")?;
    if let Some(t) = tunnel.as_mut()
        && t.server == wanted
        && matches!(t.child.try_wait(), Ok(None))
    {
        return Ok(());
    }
    *tunnel = None;
    // Whatever else listens on the port now is not to be taken for the tunnel.
    if TcpListener::bind((Ipv4Addr::LOCALHOST, PORT.load(Ordering::SeqCst))).is_err() {
        pick_port()?;
    }
    let opened = open(&wanted, PORT.load(Ordering::SeqCst), abort).map_err(|e| format!("cannot connect via {}: {e}", wanted.label()))?;
    // Turned off, or to another server, while connecting.
    if !is_on() || server().as_ref() != Some(&wanted) {
        return Err(SWITCHED.into());
    }
    *tunnel = Some(opened);
    Ok(())
}

/// What a request that began on one route and would end on another fails with.
pub const SWITCHED: &str = "Via server was switched meanwhile; open it again";

thread_local! {
    static ABORT: std::cell::RefCell<Option<std::sync::Arc<AtomicBool>>> = const { std::cell::RefCell::new(None) };
}

/// Lets `abort` cancel connecting in whatever this thread fetches from now on.
pub fn set_thread_abort(abort: std::sync::Arc<AtomicBool>) {
    ABORT.with(|a| *a.borrow_mut() = Some(abort));
}

fn current_abort() -> bool {
    ABORT.with(|a| a.borrow().as_ref().is_some_and(|f| f.load(Ordering::Relaxed)))
}

/// [`ensure`] before fetching `url`, which needs no tunnel when it is on this computer.
pub fn ensure_for(url: &str, abort: &AtomicBool) -> Result<(), String> {
    if crate::privacy::is_loopback(url) { Ok(()) } else { ensure(abort) }
}

fn open(server: &Server, port: u16, abort: &AtomicBool) -> Result<Tunnel, String> {
    let dir = crate::youtube::data_dir().ok_or("there is no folder for playr's data")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let key = match server.encrypt {
        true => Some(via_relay::load_or_create_key(&via_relay::key_path().ok_or("there is no folder for the key")?)?),
        false => None,
    };
    // With encryption the relay takes the port, and ssh one behind it.
    let ssh_port = if key.is_some() { free_port()? } else { port };
    let mut cmd = Command::new(ssh_program());
    cmd.args(ssh_args(server, ssh_port, &dir.join("ssh_known_hosts")));
    cmd.stdin(Stdio::piped()).stdout(if key.is_some() { Stdio::piped() } else { Stdio::null() }).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| format!("ssh could not be started ({e})"))?;
    let mut stderr = child.stderr.take().expect("piped");
    // Read all along: a full pipe would stop ssh.
    let said = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let mut tunnel = Tunnel { server: server.clone(), child, _stdin: None, relay: None };
    let started = Instant::now();
    if let Some(key) = key {
        let (mut stdin, stdout) = (tunnel.child.stdin.take().expect("piped"), tunnel.child.stdout.take().expect("piped"));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let helper = via_relay::start_helper(&key, &mut stdin, stdout);
            let _ = tx.send((helper, stdin));
        });
        let (helper, stdin) = loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok((Ok(helper), stdin)) => break (helper, stdin),
                // The pipe broke: ssh, about to end, says why.
                Ok((Err(e), stdin)) => {
                    drop(stdin);
                    let given = Instant::now();
                    while matches!(tunnel.child.try_wait(), Ok(None)) && given.elapsed() < Duration::from_secs(2) {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let _ = tunnel.child.kill();
                    let said = said.join().unwrap_or_default();
                    let answered = e.kind() == std::io::ErrorKind::InvalidData;
                    return Err(if answered && said.trim().is_empty() { e.to_string() } else { ssh_failure(&said) });
                }
                Err(_) if abort.load(Ordering::Relaxed) || current_abort() || !is_on() => return Err("cancelled".into()),
                Err(_) if started.elapsed() > CONNECT_WAIT => return Err("the server did not answer in time".into()),
                Err(_) => {}
            }
        };
        tunnel._stdin = Some(stdin);
        tunnel.relay = Some(Relay::start(port, key, ssh_port, helper)?);
        return Ok(tunnel);
    }
    loop {
        if let Ok(Some(_)) = tunnel.child.try_wait() {
            return Err(ssh_failure(&said.join().unwrap_or_default()));
        }
        // ssh listens once it has signed in.
        if TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), Duration::from_millis(200)).is_ok() {
            // An ssh that did not get the port ends at once: then someone else answered.
            std::thread::sleep(Duration::from_millis(200));
            if matches!(tunnel.child.try_wait(), Ok(None)) {
                return Ok(tunnel);
            }
            continue;
        }
        if abort.load(Ordering::Relaxed) || current_abort() || !is_on() {
            return Err("cancelled".into());
        }
        if started.elapsed() > CONNECT_WAIT {
            return Err("the server did not answer in time".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
