//! The encrypted link of [`crate::via`]: a SOCKS server on this computer whose connections go,
//! sealed with AES-256-GCM, through the SSH tunnel to a helper (`via_relay.py`) on the user's
//! server, which opens them and connects on from there. The address asked for and everything
//! after it are sealed, so inside SSH there is one more lock that only the two ends can open.
//!
//! Starting: playr sends the helper's source over ssh, then the key's id; the helper answers
//! `need` when it has no such key, gets it, keeps it, and says the `port` it listens on.
//!
//! A connection: the helper sends 32 random bytes and playr 32 of its own; each direction has a
//! key derived from the shared one and both, so a recorded connection cannot be replayed. Then
//! frames: a 4-byte length and the sealed data, with the frame's number as nonce. The first names
//! the target, padded to one size; the answer is a SOCKS reply code. An empty frame ends a
//! direction: an end without one is a broken connection.

use std::io::{BufRead, BufReader, Error, ErrorKind, Read, Result as IoResult, Write};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

pub type Key = [u8; 32];

const HELPER: &str = include_str!("via_relay.py");
/// The command that runs the helper: its source comes over the pipe, after its length.
pub const COMMAND: &str = "python3 -c 'import sys;r=sys.stdin.buffer;exec(r.read(int(r.readline())))'";
const MAX_FRAME: usize = 65536;
const FIRST: usize = 258;
/// Longer than the helper takes to give up on a target.
const HANDSHAKE_WAIT: Duration = Duration::from_secs(30);
/// How often a connection that waits for its client looks whether it is still wanted.
const LOOK: Duration = Duration::from_millis(100);

/// Where the key is: `%LOCALAPPDATA%\playr` on Windows (not the roaming folder, which Windows may
/// copy to other computers), else the `playr` folder of the user's configuration.
pub fn key_path() -> Option<PathBuf> {
    if cfg!(any(windows, target_os = "macos")) {
        return crate::youtube::data_dir().map(|d| d.join("via-aes.key"));
    }
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config"))).map(|d| d.join("playr").join("via-aes.key"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn random() -> Result<Key, String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|e| format!("the system gives no random numbers: {e}"))?;
    Ok(bytes)
}

/// The key in the file at `path`, made there first when there is none. A damaged one is an
/// error: it is the user's to delete.
pub fn load_or_create_key(path: &Path) -> Result<Key, String> {
    let failed = |e: Error| format!("cannot use the key file {}: {e}", path.display());
    let text = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let key = random()?;
            match save_key(path, &key) {
                // Another playr was first: its key is the one to use.
                Err(e) if e.kind() == ErrorKind::AlreadyExists => String::from_utf8_lossy(&std::fs::read(path).map_err(failed)?).into_owned(),
                saved => return saved.map(|()| key).map_err(failed),
            }
        }
        Err(e) => return Err(failed(e)),
    };
    parse_key(text.trim()).ok_or_else(|| format!("the key file {} is damaged; delete it and playr makes a new one", path.display()))
}

fn parse_key(text: &str) -> Option<Key> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut key = [0; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(key)
}

/// Never over a file that is there: that is `AlreadyExists`.
fn save_key(path: &Path, key: &Key) -> IoResult<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let part = path.with_extension(format!("{}-{}.part", std::process::id(), COUNT.fetch_add(1, Ordering::SeqCst)));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&part).and_then(|mut f| {
        f.write_all(format!("{}\n", hex(key)).as_bytes())?;
        f.sync_all()
    });
    // A link, unlike a rename, does not replace what is there, and shows the file whole.
    let saved = written.and_then(|()| std::fs::hard_link(&part, path));
    let _ = std::fs::remove_file(&part);
    saved
}

/// The key's name on the server; tells nothing about the key.
pub fn key_id(key: &Key) -> String {
    hex(&Sha256::new().chain_update(b"playr key id").chain_update(key).finalize()[..16])
}

/// Starts the helper over the pipes of its [`COMMAND`], gives it the key when it has none, and
/// returns the port it listens on there.
pub fn start_helper(key: &Key, to: &mut impl Write, from: impl Read) -> IoResult<u16> {
    write!(to, "{}\n{HELPER}{}\n", HELPER.len(), key_id(key))?;
    to.flush()?;
    // A server's login greeting may come first.
    for line in BufReader::new(from).split(b'\n') {
        match String::from_utf8_lossy(&line?).trim().strip_prefix("playr-relay ") {
            Some("need") => {
                writeln!(to, "{}", hex(key))?;
                to.flush()?;
            }
            Some(said) => {
                let port = said.strip_prefix("port ").and_then(|p| p.parse::<u16>().ok()).filter(|p| *p > 0);
                return port.ok_or_else(|| bad("the server's helper gave a wrong answer"));
            }
            None => {}
        }
    }
    Err(ErrorKind::UnexpectedEof.into())
}

fn bad(what: &str) -> Error {
    Error::new(ErrorKind::InvalidData, what)
}

struct Sealer {
    cipher: Aes256Gcm,
    count: u64,
}

impl Sealer {
    fn new(key: &Key, label: &[u8], client: &[u8; 32], server: &[u8; 32]) -> Self {
        let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(key).expect("any length is a key");
        for part in [label, client, server] {
            mac.update(part);
        }
        let derived = mac.finalize().into_bytes();
        Self { cipher: Aes256Gcm::new_from_slice(&derived).expect("32 bytes"), count: 0 }
    }

    fn nonce(&mut self) -> [u8; 12] {
        let mut nonce = [0; 12];
        nonce[4..].copy_from_slice(&self.count.to_be_bytes());
        self.count += 1;
        nonce
    }

    fn send(&mut self, to: &mut impl Write, data: &[u8]) -> IoResult<()> {
        let nonce = Nonce::from(self.nonce());
        let sealed = self.cipher.encrypt(&nonce, data).map_err(|_| bad("cannot encrypt"))?;
        // In one piece: two writes would be two packets.
        let mut frame = (sealed.len() as u32).to_be_bytes().to_vec();
        frame.extend(sealed);
        to.write_all(&frame)
    }

    fn receive(&mut self, from: &mut impl Read) -> IoResult<Vec<u8>> {
        let mut len = [0; 4];
        from.read_exact(&mut len)?;
        let len = u32::from_be_bytes(len) as usize;
        if len > MAX_FRAME + 16 {
            return Err(bad("the encrypted link sent too long a frame"));
        }
        let mut sealed = vec![0; len];
        from.read_exact(&mut sealed)?;
        let nonce = Nonce::from(self.nonce());
        self.cipher.decrypt(&nonce, &sealed[..]).map_err(|_| bad("the encrypted link was tampered with"))
    }
}

/// Opens a sealed connection to `host:port` through the SOCKS port of the tunnel. The error is
/// the SOCKS reply code for it.
fn dial(route: &Route, host: &str, port: u16) -> Result<(TcpStream, Sealer, Sealer), u8> {
    let refused = |_: Error| 1;
    let mut conn = TcpStream::connect((Ipv4Addr::LOCALHOST, route.tunnel)).map_err(refused)?;
    let shaken = (|| -> IoResult<u8> {
        conn.set_nodelay(true)?;
        conn.set_read_timeout(Some(HANDSHAKE_WAIT))?;
        conn.write_all(&[5, 1, 0])?;
        let mut method = [0; 2];
        conn.read_exact(&mut method)?;
        let [high, low] = route.helper.to_be_bytes();
        conn.write_all(&[5, 1, 0, 1, 127, 0, 0, 1, high, low])?;
        // ssh answers with an IPv4 address whatever was asked.
        let mut reply = [0; 10];
        conn.read_exact(&mut reply)?;
        Ok(reply[1])
    })();
    if shaken.map_err(refused)? != 0 {
        return Err(1);
    }
    let mut sealed = || -> IoResult<(u8, Sealer, Sealer)> {
        let mut server = [0; 32];
        conn.read_exact(&mut server)?;
        let client = random().map_err(Error::other)?;
        conn.write_all(&client)?;
        let mut up = Sealer::new(&route.key, b"playr up", &client, &server);
        let mut down = Sealer::new(&route.key, b"playr down", &client, &server);
        let mut first = [0; FIRST];
        first[0] = host.len() as u8;
        first[1..=host.len()].copy_from_slice(host.as_bytes());
        first[256..].copy_from_slice(&port.to_be_bytes());
        up.send(&mut conn, &first)?;
        let reply = down.receive(&mut conn)?;
        let [reply] = reply[..] else { return Err(bad("the server's helper gave a wrong answer")) };
        conn.set_read_timeout(None)?;
        Ok((reply, up, down))
    };
    match sealed().map_err(refused)? {
        (0, up, down) => Ok((conn, up, down)),
        (reply, ..) => Err(reply),
    }
}

/// A client that has yet to say where it wants to go: waited for a while, and only until `stop`.
struct Asking<'a> {
    client: &'a TcpStream,
    stop: &'a AtomicBool,
    until: Instant,
}

impl Read for Asking<'_> {
    fn read(&mut self, data: &mut [u8]) -> IoResult<usize> {
        loop {
            match self.client.read(data) {
                Err(e) if waited(&e) && !self.stop.load(Ordering::SeqCst) && Instant::now() < self.until => {}
                other => return other,
            }
        }
    }
}

/// Whether reading ended only because the read timeout passed.
fn waited(e: &Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

/// The target a SOCKS client asks for.
fn socks_request(conn: &mut TcpStream, stop: &AtomicBool) -> IoResult<(String, u16)> {
    let mut from = Asking { client: &conn.try_clone()?, stop, until: Instant::now() + HANDSHAKE_WAIT };
    let mut head = [0; 2];
    from.read_exact(&mut head)?;
    let mut methods = vec![0; usize::from(head[1])];
    from.read_exact(&mut methods)?;
    if head[0] != 5 || !methods.contains(&0) {
        let _ = conn.write_all(&[5, 0xff]);
        return Err(bad("not an open SOCKS 5 client"));
    }
    conn.write_all(&[5, 0])?;
    let mut request = [0; 4];
    from.read_exact(&mut request)?;
    if request[0] != 5 || request[1] != 1 {
        let _ = answer(conn, 7);
        return Err(bad("only connecting is supported"));
    }
    let host = match request[3] {
        1 => {
            let mut ip = [0; 4];
            from.read_exact(&mut ip)?;
            Ipv4Addr::from(ip).to_string()
        }
        3 => {
            let mut len = [0];
            from.read_exact(&mut len)?;
            let mut name = vec![0; usize::from(len[0])];
            from.read_exact(&mut name)?;
            String::from_utf8(name).map_err(|_| bad("the name is not text"))?
        }
        4 => {
            let mut ip = [0; 16];
            from.read_exact(&mut ip)?;
            Ipv6Addr::from(ip).to_string()
        }
        _ => {
            let _ = answer(conn, 8);
            return Err(bad("unknown kind of address"));
        }
    };
    let mut port = [0; 2];
    from.read_exact(&mut port)?;
    // The server would take it for itself.
    if host.is_empty() {
        let _ = answer(conn, 1);
        return Err(bad("no name"));
    }
    Ok((host, u16::from_be_bytes(port)))
}

fn answer(conn: &mut TcpStream, reply: u8) -> IoResult<()> {
    conn.write_all(&[5, reply, 0, 1, 0, 0, 0, 0, 0, 0])
}

/// Closing `client` from now on resets it (`on`) or ends it as usual.
fn reset_on_close(client: &TcpStream, on: bool) -> IoResult<()> {
    socket2::SockRef::from(client).set_linger(on.then_some(Duration::ZERO))
}

fn upload(mut client: &TcpStream, mut conn: &TcpStream, up: &mut Sealer, over: impl Fn() -> bool) -> IoResult<()> {
    let mut data = vec![0; MAX_FRAME];
    loop {
        match client.read(&mut data) {
            Ok(n) => {
                up.send(&mut conn, &data[..n])?;
                if n == 0 {
                    return Ok(());
                }
            }
            Err(e) if waited(&e) && !over() => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn download(mut conn: &TcpStream, mut client: &TcpStream, down: &mut Sealer) -> IoResult<()> {
    loop {
        let data = down.receive(&mut conn)?;
        if data.is_empty() {
            // First: after the shutdown the other end may be gone, and the option refused.
            reset_on_close(client, false)?;
            return client.shutdown(Shutdown::Write);
        }
        client.write_all(&data)?;
    }
}

fn serve(mut client: TcpStream, route: &Route, stop: &AtomicBool) -> IoResult<()> {
    client.set_nodelay(true)?;
    client.set_read_timeout(Some(LOOK))?;
    let (host, port) = socks_request(&mut client, stop)?;
    let (conn, mut up, mut down) = match dial(route, &host, port) {
        Ok(opened) => opened,
        Err(reply) => return answer(&mut client, reply),
    };
    answer(&mut client, 0)?;
    // A broken connection must not look like a finished one, so the client is never shut down
    // for it, which would; the wait for the client ends by looking at `broken` instead.
    reset_on_close(&client, true)?;
    let broken = AtomicBool::new(false);
    let broke = || {
        broken.store(true, Ordering::SeqCst);
        let _ = conn.shutdown(Shutdown::Both);
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let over = || broken.load(Ordering::SeqCst) || stop.load(Ordering::SeqCst);
            if upload(&client, &conn, &mut up, over).is_err() {
                broke();
            }
        });
        if download(&conn, &client, &mut down).is_err() {
            broke();
        }
    });
    Ok(())
}

struct Route {
    key: Key,
    /// The SOCKS port of the tunnel, on this computer.
    tunnel: u16,
    /// The helper's port, on the server.
    helper: u16,
}

#[derive(Default)]
struct Open {
    stop: AtomicBool,
    clients: AtomicUsize,
}

/// The SOCKS server on this computer; its connections end with it.
pub struct Relay {
    port: u16,
    open: Arc<Open>,
    accepting: Option<std::thread::JoinHandle<()>>,
}

impl Relay {
    /// Listens on `port` for connections to take to the helper listening on `helper` at the far
    /// end of the tunnel whose SOCKS port is `tunnel`.
    pub fn start(port: u16, key: Key, tunnel: u16, helper: u16) -> Result<Self, String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).map_err(|e| format!("cannot listen on a local port: {e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let route = Arc::new(Route { key, tunnel, helper });
        let open = Arc::new(Open::default());
        let shared = open.clone();
        let accepting = std::thread::spawn(move || {
            for client in listener.incoming() {
                if shared.stop.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(client) = client else {
                    // Out of sockets, say: not again at full speed.
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                };
                shared.clients.fetch_add(1, Ordering::SeqCst);
                let (route, shared) = (route.clone(), shared.clone());
                std::thread::spawn(move || {
                    let _ = serve(client, &route, &shared.stop);
                    shared.clients.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Ok(Self { port, open, accepting: Some(accepting) })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.open.stop.store(true, Ordering::SeqCst);
        // Wakes the thread that waits for a client.
        if TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).is_ok()
            && let Some(accepting) = self.accepting.take()
        {
            let _ = accepting.join();
        }
        // The connections end within a look, so that none outlives a switch; one whose client does
        // not read ends when that goes on or goes away.
        let started = Instant::now();
        while self.open.clients.load(Ordering::SeqCst) > 0 && started.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
