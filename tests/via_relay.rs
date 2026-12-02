//! `playr::via_relay`, the encrypted link of `playr::via`: the key file, starting the helper, and
//! the whole way from playr through the real helper, `src/via_relay.py` (run by a Python of this
//! computer), to a site. What stands in for `ssh -D` is a SOCKS server that records and, when told
//! to, changes what passes. Everything stays on this computer.

mod common;
mod relay_python;

use std::io::{Cursor, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::finish;
use playr::via_relay::{self, Key, Relay, key_id, load_or_create_key, start_helper};

const SOURCE: &str = include_str!("../src/via_relay.py");
const CHILD: &str = "PLAYR_TEST_CHILD";
const KEY: Key = key_from(0x11);
const KEY_HEX: &str = "1112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f30";
/// SHA-256 of "playr key id" and [`KEY`], the first 16 bytes, worked out apart from playr.
const KEY_ID: &str = "2013d4fa1d18ab8a882d20362591d0a5";
const WAIT: Duration = Duration::from_secs(40);

const fn key_from(first: u8) -> Key {
    let mut key = [0; 32];
    let mut i = 0;
    while i < 32 {
        key[i] = first + i as u8;
        i += 1;
    }
    key
}

fn fresh_dir(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("playr via relay").join(test);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

// ---------------------------------------------------------------------------------------------
// The key file.

#[test]
fn a_key_is_made_once_and_used_again() {
    let dir = fresh_dir("key made");
    let path = dir.join("new").join("folder").join("via-aes.key");

    let key = load_or_create_key(&path).expect("made");

    assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{}\n", hex(&key)));
    assert_eq!(names_in(path.parent().unwrap()), ["via-aes.key"], "nothing else is left there");
    let written = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert_eq!(load_or_create_key(&path), Ok(key));
    assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), written, "it was written again");
    let other = load_or_create_key(&dir.join("other.key")).expect("made");
    assert!(key != other, "two keys are the same");
    assert!(key != [0; 32] && other != [0; 32]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o600);
    }
}

#[test]
fn a_key_file_is_read_in_either_case_and_with_space_around_it() {
    let path = fresh_dir("key read").join("via-aes.key");
    let mut bad = Vec::new();
    for text in [KEY_HEX.to_string(), KEY_HEX.to_uppercase(), format!("{KEY_HEX}\n"), format!(" \t{KEY_HEX}\r\n\n")] {
        std::fs::write(&path, &text).unwrap();
        let actual = load_or_create_key(&path);
        expect!(bad, actual == Ok(KEY), "{text:?}: {actual:?}");
        expect!(bad, std::fs::read_to_string(&path).unwrap() == text, "{text:?}: the file was changed");
    }
    finish(bad);
}

#[test]
fn a_damaged_key_file_is_an_error_that_names_it_and_is_left_as_it_is() {
    let path = fresh_dir("key damaged").join("via-aes.key");
    let expected = Err(format!("the key file {} is damaged; delete it and playr makes a new one", path.display()));
    let cases: Vec<Vec<u8>> = vec![
        b"".to_vec(),
        b" \n".to_vec(),
        KEY_HEX[..63].into(),
        KEY_HEX[..62].into(),
        format!("{KEY_HEX}0").into(),
        format!("{KEY_HEX}00").into(),
        format!("{KEY_HEX}\n{KEY_HEX}\n").into(),
        format!("g{}", &KEY_HEX[1..]).into(),
        // Rust's own number parsing would take the plus.
        format!("+{}", &KEY_HEX[1..]).into(),
        format!("{} {}", &KEY_HEX[..31], &KEY_HEX[32..]).into(),
        // 64 bytes in fewer letters.
        "ą".repeat(32).into(),
        [0xff; 64].to_vec(),
        KEY.to_vec(),
    ];
    let mut bad = Vec::new();
    for content in cases {
        std::fs::write(&path, &content).unwrap();
        let actual = load_or_create_key(&path);
        expect!(bad, actual == expected, "{content:?}: {actual:?}");
        expect!(bad, std::fs::read(&path).unwrap() == content, "{content:?}: the file was changed");
    }
    finish(bad);
}

#[test]
fn a_key_file_that_cannot_be_read_or_made_is_an_error_that_names_it() {
    let dir = fresh_dir("key unusable");
    std::fs::write(dir.join("a file"), "").unwrap();
    let mut bad = Vec::new();
    for path in [dir.clone(), dir.join("a file").join("via-aes.key")] {
        let actual = load_or_create_key(&path);
        // The system's own words follow.
        let start = format!("cannot use the key file {}: ", path.display());
        expect!(bad, actual.as_ref().is_err_and(|e| e.starts_with(&start) && e.len() > start.len()), "{}: {actual:?}", path.display());
    }
    expect!(bad, names_in(&dir) == ["a file"], "left there: {:?}", names_in(&dir));
    finish(bad);
}

/// Two playr windows may be the first to need it.
#[test]
fn callers_that_need_a_first_key_at_once_all_get_the_one_that_stays() {
    const ROUNDS: usize = 20;
    const CALLERS: usize = 4;
    if let Some(dir) = std::env::var_os(CHILD).map(PathBuf::from) {
        let me = std::process::id();
        for round in 0..ROUNDS {
            std::fs::write(dir.join(format!("{round}.{me}.ready")), "").unwrap();
            let go = dir.join(format!("{round}.go"));
            let started = Instant::now();
            while !go.exists() {
                assert!(started.elapsed() < WAIT, "no start");
                std::hint::spin_loop();
            }
            let got = load_or_create_key(&dir.join(format!("{round}.key"))).map_or_else(|e| e, |k| hex(&k));
            std::fs::write(dir.join(format!("{round}.{me}.got")), got).unwrap();
        }
        return;
    }
    let dir = fresh_dir("key race");
    let callers: Vec<Child> = (0..CALLERS)
        .map(|_| {
            Command::new(std::env::current_exe().unwrap())
                .args(["callers_that_need_a_first_key_at_once_all_get_the_one_that_stays", "--exact"])
                .env(CHILD, &dir)
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut bad = Vec::new();
    for round in 0..ROUNDS {
        let named = |end: &str| names_in(&dir).into_iter().filter(|n| n.starts_with(&format!("{round}.")) && n.ends_with(end)).collect::<Vec<_>>();
        let all = |end: &str| {
            let started = Instant::now();
            while named(end).len() < CALLERS {
                assert!(started.elapsed() < WAIT, "round {round}: not all {end}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        all(".ready");
        std::fs::write(dir.join(format!("{round}.go")), "").unwrap();
        all(".got");
        std::thread::sleep(Duration::from_millis(20));
        let kept = std::fs::read_to_string(dir.join(format!("{round}.key"))).unwrap_or_default();
        let others: Vec<String> =
            named(".got").iter().map(|n| std::fs::read_to_string(dir.join(n)).unwrap()).filter(|k| k != kept.trim_end()).collect();
        expect!(bad, others.is_empty(), "round {round}: {} of {CALLERS} got another key than the one kept, or an error: {others:?}", others.len());
    }
    for mut caller in callers {
        assert!(caller.wait().unwrap().success());
    }
    finish(bad);
}

#[test]
fn the_key_is_where_the_system_keeps_settings_of_this_computer() {
    if std::env::var_os(CHILD).is_none() {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["the_key_is_where_the_system_keeps_settings_of_this_computer", "--exact", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && said.contains("1 passed"), "{said}");
        return;
    }
    let set = |name: &str, value: Option<&str>| match value {
        // The child runs this one test; no other thread reads the environment.
        Some(v) => unsafe { std::env::set_var(name, v) },
        None => unsafe { std::env::remove_var(name) },
    };
    let file = |parts: &[&str]| Some(parts.iter().collect::<PathBuf>());
    if cfg!(windows) {
        set("APPDATA", Some("roaming"));
        set("LOCALAPPDATA", Some("local"));
        assert_eq!(via_relay::key_path(), file(&["local", "playr", "via-aes.key"]));
    } else if cfg!(target_os = "linux") {
        // (XDG_CONFIG_HOME, HOME, expected)
        let in_home = file(&["/home/h", ".config", "playr", "via-aes.key"]);
        let cases = [
            (Some("/xdg"), Some("/home/h"), file(&["/xdg", "playr", "via-aes.key"])),
            (Some(""), Some("/home/h"), in_home.clone()),
            (None, Some("/home/h"), in_home),
            (None, None, None),
        ];
        for (xdg, home, expected) in cases {
            set("XDG_DATA_HOME", Some("/data"));
            set("XDG_CONFIG_HOME", xdg);
            set("HOME", home);
            assert_eq!(via_relay::key_path(), expected, "{xdg:?} {home:?}");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Starting the helper.

#[test]
fn the_keys_id_is_part_of_its_hash() {
    assert_eq!(key_id(&KEY), KEY_ID);
}

#[test]
fn the_helper_gets_its_source_and_the_keys_id_and_the_key_only_when_it_asks() {
    let without = format!("{}\n{SOURCE}{KEY_ID}\n", SOURCE.len());
    let with = format!("{without}{KEY_HEX}\n");
    // (what the server says, whether it asks for the key)
    let cases = [
        ("playr-relay port 4711\n", false),
        ("playr-relay port 4711\r\n", false),
        ("playr-relay port 4711", false),
        ("Welcome to the server\n\nport 12\nneed\nplayr-relayport 13\nplayr-relay port 4711\n", false),
        ("Zażółć\nplayr-relay port 4711\n", false),
        ("playr-relay need\nplayr-relay port 4711\n", true),
        ("Welcome\r\nplayr-relay need\r\nmore words\r\nplayr-relay port 4711\r\n", true),
    ];
    let mut bad = Vec::new();
    for (said, asks) in cases {
        let mut to = Vec::new();
        let port = start_helper(&KEY, &mut to, Cursor::new(said));
        expect!(bad, matches!(port, Ok(4711)), "{said:?}: {port:?}");
        expect!(bad, to == if asks { with.as_bytes() } else { without.as_bytes() }, "{said:?}: sent ...{:?}", String::from_utf8_lossy(&to[to.len() - 110..]));
    }
    finish(bad);
}

/// A greeting in another encoding is skipped as any other.
#[test]
fn a_login_greeting_that_is_not_utf8_is_skipped() {
    let port = start_helper(&KEY, &mut Vec::new(), Cursor::new(b"Willkommen in M\xfcnchen\nplayr-relay port 4711\n".to_vec()));
    assert_eq!(port.map_err(|e| e.to_string()), Ok(4711));
}

#[test]
fn a_wrong_answer_or_none_is_an_error() {
    let wrong = (ErrorKind::InvalidData, "the server's helper gave a wrong answer");
    let mut bad = Vec::new();
    for said in ["port 0", "port 65536", "port -1", "port x", "port ", "port", "wat", "needs"] {
        let actual = start_helper(&KEY, &mut Vec::new(), Cursor::new(format!("playr-relay {said}\n"))).map_err(|e| (e.kind(), e.to_string()));
        expect!(bad, actual == Err((wrong.0, wrong.1.to_string())), "{said:?}: {actual:?}");
    }
    for said in ["", "Welcome\n", "playr-relay need\n"] {
        let actual = start_helper(&KEY, &mut Vec::new(), Cursor::new(said)).map_err(|e| e.kind());
        expect!(bad, actual == Err(ErrorKind::UnexpectedEof), "{said:?}: {actual:?}");
    }
    finish(bad);
}

#[test]
fn a_pipe_that_broke_is_an_error() {
    struct Broken;
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let actual = start_helper(&KEY, &mut Broken, Cursor::new("playr-relay port 4711\n"));
    assert_eq!(actual.map_err(|e| e.kind()), Err(ErrorKind::BrokenPipe));
}

// ---------------------------------------------------------------------------------------------
// The real helper.

struct Helper {
    child: Child,
    stdin: Option<ChildStdin>,
    port: u16,
    /// All that playr wrote to it.
    sent: Vec<u8>,
}

struct Tee<'a>(&'a mut ChildStdin, &'a mut Vec<u8>);

impl Write for Tee<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let n = self.0.write(bytes)?;
        self.1.extend(&bytes[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl Helper {
    fn start(python: &relay_python::Python, config: &Path, key: &Key) -> Self {
        let mut child = python.helper(config).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().expect("start Python");
        let (mut stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let mut sent = Vec::new();
        match start_helper(key, &mut Tee(&mut stdin, &mut sent), stdout) {
            Ok(port) => Self { child, stdin: Some(stdin), port, sent },
            Err(e) => {
                let _ = child.kill();
                panic!("the helper did not start: {e}");
            }
        }
    }

    fn got_key(&self) -> bool {
        String::from_utf8_lossy(&self.sent).contains(KEY_HEX)
    }

    /// Closes its input; how it ended.
    fn end(&mut self) -> Option<i32> {
        self.stdin = None;
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the helper still runs though its input has ended");
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    /// A bit of the frame's sealed bytes: the one at this place, or the last for a big one.
    Flip(usize),
    Drop,
    Twice,
    CutBefore,
    CutInside,
    /// The length it starts with is one more than any frame's.
    TooLong,
}

const LAST: usize = usize::MAX - 4;

/// What to do to the frame with this number, counted from 0, going this way.
type Plan = Option<(Way, usize, Change)>;

struct Passed {
    target: String,
    up: Vec<u8>,
    down: Vec<u8>,
    up_frames: Vec<usize>,
}

/// As `ssh -D`: takes every connection to the port it asks for on this computer.
struct Socks {
    port: u16,
    passed: Arc<Mutex<Vec<Passed>>>,
}

fn read_n(conn: &mut impl Read, n: usize) -> Option<Vec<u8>> {
    let mut bytes = vec![0; n];
    conn.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

/// Answers one SOCKS request; the address asked for.
fn answer_socks(conn: &mut TcpStream) -> Option<(Vec<u8>, u16)> {
    assert_eq!(read_n(conn, 3)?, [5, 1, 0]);
    conn.write_all(&[5, 0]).ok()?;
    assert_eq!(read_n(conn, 4)?, [5, 1, 0, 1]);
    let ip = read_n(conn, 4)?;
    let port = read_n(conn, 2)?;
    conn.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).ok()?;
    Some((ip, u16::from_be_bytes([port[0], port[1]])))
}

impl Socks {
    fn start(plan: Plan) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let passed = Arc::new(Mutex::new(Vec::new()));
        let all = passed.clone();
        std::thread::spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let all = all.clone();
                std::thread::spawn(move || {
                    let (ip, port) = answer_socks(&mut conn)?;
                    let at = {
                        let mut all = all.lock().unwrap();
                        all.push(Passed { target: format!("{ip:?}:{port}"), up: vec![], down: vec![], up_frames: vec![] });
                        all.len() - 1
                    };
                    let out = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).ok()?;
                    let (conn, out) = (Arc::new(conn), Arc::new(out));
                    let (from, to, log) = (conn.clone(), out.clone(), all.clone());
                    std::thread::spawn(move || pass(&from, &to, Way::Up, plan, &log, at));
                    pass(&out, &conn, Way::Down, plan, &all, at)
                });
            }
        });
        Self { port, passed }
    }
}

/// Passes the 32 random bytes and then frame after frame, until the end of either.
fn pass(mut from: &TcpStream, mut to: &TcpStream, way: Way, plan: Plan, log: &Mutex<Vec<Passed>>, at: usize) -> Option<()> {
    let mut send = |bytes: &[u8], frame: bool| {
        {
            let passed = &mut log.lock().unwrap()[at];
            match way {
                Way::Up => &mut passed.up,
                Way::Down => &mut passed.down,
            }
            .extend(bytes);
            if frame && way == Way::Up {
                passed.up_frames.push(bytes.len());
            }
        }
        to.write_all(bytes).ok()
    };
    let done = (|| {
        send(&read_n(&mut from, 32)?, false)?;
        for number in 0.. {
            let mut frame = read_n(&mut from, 4)?;
            let len = u32::from_be_bytes(frame[..].try_into().unwrap()) as usize;
            frame.extend(read_n(&mut from, len)?);
            let change = plan.filter(|(w, n, _)| (*w, *n) == (way, number)).map(|(.., c)| c);
            match change {
                Some(Change::Flip(place)) => {
                    let place = (4 + place).min(frame.len() - 1);
                    frame[place] ^= 1;
                }
                Some(Change::Drop) => continue,
                Some(Change::Twice) => send(&frame, true)?,
                Some(Change::CutBefore) => return None,
                Some(Change::CutInside) => {
                    send(&frame[..frame.len() / 2], true)?;
                    return None;
                }
                Some(Change::TooLong) => frame[..4].copy_from_slice(&(65536u32 + 17).to_be_bytes()),
                None => {}
            }
            send(&frame, true)?;
        }
        Some(())
    })();
    let _ = to.shutdown(Shutdown::Write);
    done
}

/// A site on this computer, and how many came to it.
struct Site {
    port: u16,
    visits: Arc<Mutex<usize>>,
}

fn site(serve: impl Fn(TcpStream) + Send + Sync + 'static) -> Site {
    site_at(Ipv4Addr::LOCALHOST.into(), serve).unwrap()
}

fn site_at(ip: IpAddr, serve: impl Fn(TcpStream) + Send + Sync + 'static) -> std::io::Result<Site> {
    let listener = TcpListener::bind((ip, 0))?;
    let port = listener.local_addr()?.port();
    let visits = Arc::new(Mutex::new(0));
    let count = visits.clone();
    let serve = Arc::new(serve);
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            *count.lock().unwrap() += 1;
            let serve = serve.clone();
            std::thread::spawn(move || serve(conn));
        }
    });
    Ok(Site { port, visits })
}

/// Bytes that differ from those near them.
fn pattern(len: usize, seed: u32) -> Vec<u8> {
    (0..len as u32).map(|i| (i.wrapping_mul(2_654_435_761).wrapping_add(seed << 13) >> 13) as u8).collect()
}

/// The tests read and write one socket from two places through `&TcpStream`, never through
/// `try_clone`: on Windows a clone is inherited by any program started meanwhile, here by another
/// test's Python, and a socket whose last owner is killed is reset instead of closed.
fn read_all(conn: impl std::borrow::Borrow<TcpStream>) -> (Vec<u8>, std::io::Result<()>) {
    let mut conn = conn.borrow();
    conn.set_read_timeout(Some(WAIT)).unwrap();
    let mut got = Vec::new();
    let end = conn.read_to_end(&mut got).map(|_| ());
    (got, end)
}

struct Link {
    dir: PathBuf,
    python: relay_python::Python,
    helper: Helper,
    socks: Socks,
    relay: Relay,
}

/// The whole way; `None` when this computer has no Python for it.
fn link(test: &str, plan: Plan) -> Option<Link> {
    let dir = fresh_dir(test);
    let python = relay_python::find(&dir)?;
    let helper = Helper::start(&python, &dir.join("config"), &KEY);
    let socks = Socks::start(plan);
    let relay = Relay::start(0, KEY, socks.port, helper.port).expect("the relay listens");
    Some(Link { dir, python, helper, socks, relay })
}

/// A SOCKS client that gets as far as the method.
fn greeted(port: u16) -> TcpStream {
    let mut conn = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("the relay takes connections");
    conn.set_read_timeout(Some(WAIT)).unwrap();
    conn.write_all(&[5, 2, 2, 0]).unwrap();
    assert_eq!(read_n(&mut conn, 2), Some(vec![5, 0]));
    conn
}

fn name(host: &str) -> Vec<u8> {
    let mut bytes = vec![3, host.len() as u8];
    bytes.extend(host.as_bytes());
    bytes
}

/// Asks for an address; the connection, or the reply code.
fn connect(relay: u16, address: &[u8], port: u16) -> Result<TcpStream, u8> {
    let mut conn = greeted(relay);
    let mut request = vec![5, 1, 0];
    request.extend(address);
    request.extend(port.to_be_bytes());
    conn.write_all(&request).unwrap();
    let reply = read_n(&mut conn, 10).expect("an answer");
    assert_eq!((reply[0], &reply[2..]), (5, &[0u8, 1, 0, 0, 0, 0, 0, 0][..]));
    if reply[1] == 0 { Ok(conn) } else { Err(reply[1]) }
}

const LOCAL: [u8; 5] = [1, 127, 0, 0, 1];

#[test]
fn names_and_both_kinds_of_addresses_are_reached() {
    let Some(link) = link("targets", None) else { return };
    let greet = |text: &'static [u8]| move |mut conn: TcpStream| drop(conn.write_all(text));
    let four = site(greet(b"site four"));
    let six = site_at(Ipv6Addr::LOCALHOST.into(), greet(b"site six"));
    let mut v6 = vec![4];
    v6.extend(Ipv6Addr::LOCALHOST.octets());
    let mut cases = vec![("name", name("localhost"), four.port, "site four"), ("IPv4", LOCAL.to_vec(), four.port, "site four")];
    match &six {
        Ok(six) => cases.push(("IPv6", v6, six.port, "site six")),
        Err(e) => eprintln!("IPv6 is not tested, this computer has none: {e}"),
    }
    for (what, address, port, expected) in &cases {
        let conn = connect(link.relay.port(), address, *port).unwrap_or_else(|e| panic!("{what}: {e}"));
        let (got, end) = read_all(conn);
        assert_eq!((String::from_utf8(got).unwrap().as_str(), end.is_ok()), (*expected, true), "{what}");
    }
    let targets: Vec<String> = link.socks.passed.lock().unwrap().iter().map(|p| p.target.clone()).collect();
    assert_eq!(targets, vec![format!("[127, 0, 0, 1]:{}", link.helper.port); cases.len()], "ssh is asked for the helper alone");
}

#[test]
fn a_megabyte_each_way_arrives_whole_after_the_client_closed_its_half() {
    let Some(link) = link("megabyte", None) else { return };
    let (up, down) = (pattern(1_000_003, 1), pattern(1_048_577, 2));
    let (got_tx, got) = std::sync::mpsc::channel();
    let answer = down.clone();
    let site = site(move |mut conn| {
        let (got, end) = read_all(&conn);
        got_tx.send((got, end.is_ok())).unwrap();
        conn.write_all(&answer).unwrap();
    });

    let mut conn = connect(link.relay.port(), &name("localhost"), site.port).unwrap();
    conn.write_all(&up).unwrap();
    conn.shutdown(Shutdown::Write).unwrap();

    let (sent, whole) = got.recv_timeout(WAIT).expect("the site saw the end");
    assert!(sent == up && whole, "the site got {} of {} bytes, whole end {whole}", sent.len(), up.len());
    let (received, end) = read_all(conn);
    assert!(received == down && end.is_ok(), "the client got {} of {} bytes, end {end:?}", received.len(), down.len());
}

#[test]
fn the_client_still_sends_after_the_site_closed_its_half() {
    let Some(link) = link("site half", None) else { return };
    let (got_tx, got) = std::sync::mpsc::channel();
    let site = site(move |mut conn| {
        conn.write_all(b"I am done").unwrap();
        conn.shutdown(Shutdown::Write).unwrap();
        got_tx.send(read_all(conn).0).unwrap();
    });

    let mut conn = connect(link.relay.port(), &LOCAL, site.port).unwrap();
    let mut said = Vec::new();
    conn.read_to_end(&mut said).unwrap();
    conn.write_all(b"but I am not").unwrap();
    conn.shutdown(Shutdown::Write).unwrap();

    assert_eq!((said.as_slice(), got.recv_timeout(WAIT).unwrap().as_slice()), (&b"I am done"[..], &b"but I am not"[..]));
}

#[test]
fn connections_at_the_same_time_do_not_mix() {
    let Some(link) = link("at once", None) else { return };
    let site = site(|conn| {
        let _ = std::io::copy(&mut &conn, &mut &conn);
        let _ = conn.shutdown(Shutdown::Write);
    });
    let (relay, port) = (link.relay.port(), site.port);
    let clients: Vec<_> = (1..=6u32)
        .map(|i| {
            std::thread::spawn(move || {
                let data = pattern(150_000 + i as usize, i);
                let to = Arc::new(connect(relay, &LOCAL, port).unwrap());
                let from = to.clone();
                let reader = std::thread::spawn(move || read_all(&*from));
                (&*to).write_all(&data).unwrap();
                to.shutdown(Shutdown::Write).unwrap();
                let (got, end) = reader.join().unwrap();
                (got == data && end.is_ok(), got.len())
            })
        })
        .collect();
    for (i, client) in (1..).zip(clients) {
        assert_eq!(client.join().unwrap(), (true, 150_000 + i), "connection {i}");
    }
}

/// Reply codes of RFC 1928: 1 general failure, 4 host unreachable, 5 refused.
#[test]
fn a_target_that_cannot_be_reached_is_told_by_its_code() {
    let Some(link) = link("unreached", None) else { return };
    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
    let mut bad = Vec::new();
    let too_long = "a".repeat(255);
    for (what, address, port, code) in [
        ("a closed port", LOCAL.to_vec(), closed, 5),
        ("an unknown name", name("unknown.invalid"), 80, 4),
        ("a name with a label too long", name(&too_long), 80, 1),
        ("a name with an empty label", name("a..b"), 80, 1),
    ] {
        let actual = connect(link.relay.port(), &address, port).err();
        expect!(bad, actual == Some(code), "{what}: {actual:?}, expected {code}");
    }
    let frames: Vec<usize> = link.socks.passed.lock().unwrap().iter().map(|p| p.up_frames[0]).collect();
    // The length, what names the target in one size, and the seal.
    expect!(bad, frames == [4 + 258 + 16; 4], "the first frame tells the name's length: {frames:?}");
    finish(bad);
}

/// Reply codes of RFC 1928: 7 command not supported, 8 address type not supported.
#[test]
fn what_is_not_a_plain_socks_connect_is_refused_before_anything_is_sent_on() {
    let socks = Socks::start(None);
    let relay = Relay::start(0, KEY, socks.port, 9).unwrap();
    for (what, hello) in [("only a password", &[5, 1, 2][..]), ("no method", &[5, 0]), ("SOCKS 4", &[4, 1, 0])] {
        let mut conn = TcpStream::connect((Ipv4Addr::LOCALHOST, relay.port())).unwrap();
        conn.set_read_timeout(Some(WAIT)).unwrap();
        conn.write_all(hello).unwrap();
        assert_eq!(read_all(conn).0, [5, 0xff], "{what}");
    }
    for (request, code) in [([5, 2, 0, 1], 7), ([5, 3, 0, 1], 7), ([4, 1, 0, 1], 7), ([5, 1, 0, 2], 8), ([5, 1, 0, 5], 8)] {
        let mut conn = greeted(relay.port());
        conn.write_all(&request).unwrap();
        assert_eq!(read_all(conn).0, [5, code, 0, 1, 0, 0, 0, 0, 0, 0], "{request:?}");
    }
    assert_eq!(socks.passed.lock().unwrap().len(), 0);
}

#[test]
fn without_the_tunnel_or_the_helper_the_answer_is_an_error() {
    let dead = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
    let relay = Relay::start(0, KEY, dead, 9).unwrap();
    assert_eq!(connect(relay.port(), &LOCAL, 80).err(), Some(1), "no tunnel");

    // ssh's answer when nothing listens there.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let tunnel = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        read_n(&mut conn, 3);
        conn.write_all(&[5, 0]).unwrap();
        read_n(&mut conn, 10);
        conn.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
    });
    let relay = Relay::start(0, KEY, tunnel, 9).unwrap();
    assert_eq!(connect(relay.port(), &LOCAL, 80).err(), Some(1), "no helper");
}

fn holds(bytes: &[u8], part: &[u8]) -> bool {
    bytes.windows(part.len()).any(|w| w == part)
}

#[test]
fn neither_the_address_nor_the_data_nor_the_key_is_readable_on_the_way() {
    let Some(link) = link("readable", None) else { return };
    let (question, answer) = (b"GET /watch?v=SYNTHETIC-LINK", b"SYNTHETIC-ANSWER of the site");
    let site = site(move |mut conn| {
        read_n(&mut conn, question.len()).unwrap();
        conn.write_all(answer).unwrap();
    });

    for _ in 0..2 {
        let mut conn = connect(link.relay.port(), &name("localhost"), site.port).unwrap();
        conn.write_all(question).unwrap();
        let mut got = vec![0; answer.len()];
        conn.read_exact(&mut got).unwrap();
        assert_eq!(got, answer);
    }

    let passed = link.socks.passed.lock().unwrap();
    assert_eq!(passed.len(), 2);
    for p in passed.iter() {
        assert!(p.up.len() >= 32 + 278 + 20 + question.len() && p.down.len() >= 32 + 21 + 20 + answer.len(), "{} up, {} down", p.up.len(), p.down.len());
        for (what, part) in [("name", &b"localhost"[..]), ("question", &question[..]), ("answer", &answer[..]), ("part of the data", b"SYNTHETIC"), ("key", &KEY)] {
            assert!(!holds(&p.up, part) && !holds(&p.down, part), "the {what} passed readable");
        }
    }
    // The same twice looks different: every connection has keys of its own.
    assert!(passed[0].up[32..310] != passed[1].up[32..310], "the same address is sealed the same");
    assert!(passed[0].down[32..53] != passed[1].down[32..53], "the same answer is sealed the same");
}

#[test]
fn the_same_data_twice_is_not_the_same_on_the_way() {
    let Some(link) = link("same twice", None) else { return };
    let (up, down) = (pattern(30_000, 3), pattern(40_000, 4));
    let (length, answer) = (up.len(), down.clone());
    let site = site(move |mut conn| {
        read_n(&mut conn, length).unwrap();
        conn.write_all(&answer).unwrap();
    });
    for _ in 0..2 {
        let mut conn = connect(link.relay.port(), &LOCAL, site.port).unwrap();
        conn.write_all(&up).unwrap();
        assert!(read_all(conn).0 == down);
    }

    let passed = link.socks.passed.lock().unwrap();
    assert_eq!(passed.len(), 2);
    let pieces = |bytes: &[u8]| bytes.chunks_exact(8).map(<[u8]>::to_vec).collect::<Vec<_>>();
    for (what, first, second, start, size) in
        [("up", &passed[0].up, &passed[1].up, 310, up.len()), ("down", &passed[0].down, &passed[1].down, 53, down.len())]
    {
        assert!(first.len() > start + size && second.len() > start + size, "{what}: {} and {} bytes", first.len(), second.len());
        // Data sealed the same would be the same at the same place, frame lengths apart.
        let same = pieces(&first[start + 8..]).into_iter().zip(pieces(&second[start + 8..])).filter(|(a, b)| a == b).count();
        assert_eq!(same, 0, "{what}: pieces of 8 bytes are the same both times");
    }
}

/// A broken connection is told by closing it. On Windows a socket that was cloned is inherited
/// by any program started meanwhile (yt-dlp, ssh), and is not closed until that program ends.
#[test]
fn a_broken_connection_is_told_at_once_though_a_program_was_started_meanwhile() {
    if std::env::var_os(CHILD).is_some() {
        std::thread::sleep(WAIT);
        return;
    }
    let Some(link) = link("inherited", Some((Way::Down, 2, Change::CutBefore))) else { return };
    let site = site(|mut conn| drop(conn.write_all(&pattern(300_000, 7))));
    let mut conn = greeted(link.relay.port());
    let mut program = Command::new(std::env::current_exe().unwrap())
        .args(["a_broken_connection_is_told_at_once_though_a_program_was_started_meanwhile", "--exact"])
        .env(CHILD, "1")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut request = vec![5, 1, 0];
    request.extend(LOCAL);
    request.extend(site.port.to_be_bytes());
    conn.write_all(&request).unwrap();
    assert_eq!(read_n(&mut conn, 10), Some(vec![5, 0, 0, 1, 0, 0, 0, 0, 0, 0]));
    conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

    let end = conn.read_to_end(&mut Vec::new()).map_err(|e| e.kind());

    let _ = program.kill();
    let _ = program.wait();
    assert_eq!(end, Err(ErrorKind::ConnectionReset));
}

#[test]
fn a_name_that_is_empty_is_refused_and_nothing_is_sent_on() {
    let Some(link) = link("empty name", None) else { return };
    let site = site(|_| {});

    assert_eq!(connect(link.relay.port(), &name(""), site.port).err(), Some(1));

    assert_eq!((*site.visits.lock().unwrap(), link.socks.passed.lock().unwrap().len()), (0, 0));
}

#[test]
fn another_key_opens_nothing() {
    let Some(link) = link("wrong key", None) else { return };
    let site = site(|_| {});
    let relay = Relay::start(0, key_from(0x12), link.socks.port, link.helper.port).unwrap();

    assert_eq!(connect(relay.port(), &LOCAL, site.port).err(), Some(1));
    assert_eq!(*site.visits.lock().unwrap(), 0, "the site was reached with a wrong key");

    assert!(connect(link.relay.port(), &LOCAL, site.port).is_ok(), "the right key still works");
}

#[test]
fn a_changed_or_cut_start_connects_nowhere() {
    for way in [Way::Up, Way::Down] {
        for change in [Change::Flip(0), Change::Flip(LAST), Change::CutInside, Change::CutBefore, Change::TooLong] {
            let Some(link) = link("start", Some((way, 0, change))) else { return };
            let site = site(|mut conn| drop(conn.write_all(b"hello")));
            assert_eq!(connect(link.relay.port(), &LOCAL, site.port).err(), Some(1), "{way:?} {change:?}");
            // The server answers after it has connected, so a spoilt answer finds it connected.
            if way == Way::Up {
                assert_eq!(*site.visits.lock().unwrap(), 0, "{change:?}");
            }
        }
    }
}

/// Downloads or uploads 300,000 bytes, the frame with this number treated so: what arrived, how
/// it ended, and the original.
fn tampered(test: &str, way: Way, number: usize, change: Change) -> Option<(Vec<u8>, std::io::Result<()>, Vec<u8>)> {
    let link = link(test, Some((way, number, change)))?;
    let data = pattern(300_000, 7);
    let (got_tx, got_rx) = std::sync::mpsc::channel();
    let serve = data.clone();
    let site = site(move |mut conn| match way {
        Way::Down => {
            let _ = conn.write_all(&serve);
            let _ = conn.shutdown(Shutdown::Write);
            let _ = read_all(conn);
        }
        Way::Up => drop(got_tx.send(read_all(conn))),
    });
    let mut conn = connect(link.relay.port(), &LOCAL, site.port).unwrap();
    let (got, end) = match way {
        Way::Down => read_all(conn),
        Way::Up => {
            let _ = conn.write_all(&data);
            let _ = conn.shutdown(Shutdown::Write);
            got_rx.recv_timeout(WAIT).expect("the site saw an end")
        }
    };
    Some((got, end, data))
}

const CHANGES: [Change; 7] = [Change::Flip(0), Change::Flip(100), Change::Flip(LAST), Change::Drop, Change::CutBefore, Change::CutInside, Change::TooLong];

#[test]
fn changed_dropped_repeated_or_cut_data_never_gets_through() {
    let mut bad = Vec::new();
    for way in [Way::Up, Way::Down] {
        for change in CHANGES.into_iter().chain([Change::Twice]) {
            let Some((got, _, data)) = tampered("tampered", way, 2, change) else { return };
            expect!(bad, got.len() < data.len(), "{way:?} {change:?}: all of the {} bytes came through", data.len());
            expect!(bad, data.starts_with(&got), "{way:?} {change:?}: {} bytes came through, not the ones sent", got.len());
        }
    }
    finish(bad);
}

/// A stream without a length ends where its connection ends: a clean end would make a part of it
/// look like all of it.
#[test]
fn a_download_that_was_tampered_with_or_cut_ends_as_a_broken_connection() {
    let mut bad = Vec::new();
    for change in CHANGES {
        let Some((got, end, data)) = tampered("broken download", Way::Down, 2, change) else { return };
        expect!(bad, end.is_err(), "{change:?}: {} of {} bytes and then a clean end", got.len(), data.len());
    }
    finish(bad);
}

#[test]
fn an_upload_that_was_tampered_with_or_cut_ends_as_a_broken_connection() {
    let mut bad = Vec::new();
    for change in CHANGES {
        let Some((got, end, data)) = tampered("broken upload", Way::Up, 2, change) else { return };
        expect!(bad, end.is_err(), "{change:?}: {} of {} bytes and then a clean end", got.len(), data.len());
    }
    finish(bad);
}

#[test]
fn a_recorded_connection_cannot_be_replayed_to_the_server() {
    let Some(link) = link("replay up", None) else { return };
    let site = site(|conn| drop(read_all(conn)));
    let mut conn = connect(link.relay.port(), &LOCAL, site.port).unwrap();
    conn.write_all(b"once").unwrap();
    conn.shutdown(Shutdown::Write).unwrap();
    assert_eq!(read_all(conn).0, b"");
    let recorded = link.socks.passed.lock().unwrap()[0].up.clone();
    assert!(recorded.len() > 310, "{} bytes recorded", recorded.len());

    let mut again = TcpStream::connect((Ipv4Addr::LOCALHOST, link.helper.port)).unwrap();
    again.write_all(&recorded).unwrap();
    again.shutdown(Shutdown::Write).unwrap();

    let (answer, _) = read_all(again);
    assert!(answer.len() <= 32, "the server answered {} bytes after its random ones", answer.len() - 32);
    assert_eq!(*site.visits.lock().unwrap(), 1, "the site was reached again");
}

#[test]
fn a_recorded_answer_cannot_be_replayed_to_playr() {
    let Some(link) = link("replay down", None) else { return };
    let site = site(|mut conn| drop(conn.write_all(b"once")));
    let conn = connect(link.relay.port(), &LOCAL, site.port).unwrap();
    assert_eq!(read_all(conn).0, b"once");
    let recorded = link.socks.passed.lock().unwrap()[0].down.clone();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        answer_socks(&mut conn);
        let _ = conn.write_all(&recorded);
        read_all(conn)
    });
    let replayed = Relay::start(0, KEY, port, link.helper.port).unwrap();

    assert_eq!(connect(replayed.port(), &LOCAL, site.port).err(), Some(1));
}

#[test]
fn the_server_asks_for_the_key_once_and_keeps_it() {
    let Some(link) = link("key kept", None) else { return };
    let keys = link.dir.join("config").join("playr").join("keys");
    let file = keys.join(format!("{KEY_ID}.key"));
    assert!(link.helper.got_key(), "the first time it has none");
    assert_eq!(names_in(&keys), [format!("{KEY_ID}.key")]);
    assert_eq!(std::fs::read_to_string(&file).unwrap().trim_end(), KEY_HEX);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!((mode(&file), mode(&keys)), (0o600, 0o700));
    }

    let again = Helper::start(&link.python, &link.dir.join("config"), &KEY);
    assert!(!again.got_key(), "it has the key and got it again");
    let relay = Relay::start(0, KEY, link.socks.port, again.port).unwrap();
    let site = site(|mut conn| drop(conn.write_all(b"with the kept key")));
    assert_eq!(read_all(connect(relay.port(), &LOCAL, site.port).unwrap()).0, b"with the kept key");

    let mut bad = Vec::new();
    for damaged in ["", "zz", &KEY_HEX[..62], &hex(&key_from(0x12)), "\u{0}"] {
        std::fs::write(&file, damaged).unwrap();
        let helper = Helper::start(&link.python, &link.dir.join("config"), &KEY);
        expect!(bad, helper.got_key(), "a damaged key ({damaged:?}) was not asked for again");
        expect!(bad, std::fs::read_to_string(&file).unwrap().trim_end() == KEY_HEX, "{damaged:?} was not mended");
    }
    finish(bad);

    // Another computer's key stands beside it.
    let other = key_from(0x12);
    Helper::start(&link.python, &link.dir.join("config"), &other);
    let mut both = vec![format!("{KEY_ID}.key"), format!("{}.key", key_id(&other))];
    both.sort();
    assert_eq!(names_in(&keys), both);
    assert_eq!(std::fs::read_to_string(&file).unwrap().trim_end(), KEY_HEX);
}

#[test]
fn the_helper_says_why_it_cannot_start() {
    let dir = fresh_dir("helper errors");
    let Some(python) = relay_python::find(&dir) else { return };
    let config = dir.join("config");
    let a_file = dir.join("a file");
    std::fs::write(&a_file, "").unwrap();
    let damaged = "the key arrived damaged";
    let other = hex(&key_from(0x12));
    // (the server's config folder, the id, the key, its last words)
    let cases = [
        (&config, "", "", "the key's name is malformed"),
        (&config, "../../etc/passwd", "", "the key's name is malformed"),
        (&config, &KEY_ID[1..], "", "the key's name is malformed"),
        (&config, KEY_ID, "", damaged),
        (&config, KEY_ID, "xyz", damaged),
        (&config, KEY_ID, &KEY_HEX[..62], damaged),
        (&config, KEY_ID, &other, damaged),
        // The system's own words follow.
        (&a_file, KEY_ID, KEY_HEX, "the server could not keep the key: "),
    ];
    let mut bad = Vec::new();
    for (config, id, key, expected) in cases {
        let mut child = python.helper(config).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let _ = write!(stdin, "{}\n{SOURCE}{id}\n{key}\n", SOURCE.len());
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr).trim_end().to_string();
        let as_expected = if expected.ends_with(' ') { said.starts_with(expected) && said.len() > expected.len() } else { said == expected };
        expect!(bad, as_expected && out.status.code() == Some(1), "{id:?} {key:?}: {:?} {said:?}, expected {expected:?}", out.status.code());
        expect!(bad, !String::from_utf8_lossy(&out.stdout).contains("port"), "{id:?} {key:?}: it listens all the same");
    }
    expect!(bad, !config.exists(), "a wrong key was kept");
    finish(bad);
}

#[test]
fn the_helper_ends_when_playr_is_gone() {
    let Some(mut link) = link("helper ends", None) else { return };
    let site = site(|conn| drop(read_all(conn)));
    let _open = connect(link.relay.port(), &LOCAL, site.port).unwrap();

    assert_eq!(link.helper.end(), Some(0));
}

// ---------------------------------------------------------------------------------------------
// The relay itself.

#[test]
fn closing_the_relay_ends_its_connections_and_frees_the_port() {
    let Some(link) = link("closing", None) else { return };
    let site = site(|conn| drop(read_all(conn)));
    let port = link.relay.port();
    assert_ne!(port, 0);
    let mut relay = Some(link.relay);
    let mut bad = Vec::new();
    for what in ["open", "idle", "both"] {
        // Not closed by this end before the port is taken again, as a player's are not.
        let mut clients = Vec::new();
        if what != "idle" {
            clients.push(connect(port, &LOCAL, site.port).unwrap());
        }
        if what != "open" {
            clients.push(greeted(port));
        }

        let started = Instant::now();
        relay = None;

        // They are idle and end within a look (0.1 s), long before the second it waits at most.
        expect!(bad, started.elapsed() < Duration::from_millis(900), "{what}: closing took {:?}", started.elapsed());
        for conn in &mut clients {
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let end = conn.read(&mut [0; 1]).map_err(|e| e.kind());
            expect!(bad, matches!(end, Ok(0) | Err(ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted)), "{what}: {end:?}");
        }
        match Relay::start(port, KEY, link.socks.port, link.helper.port) {
            Ok(again) => relay = Some(again),
            Err(e) => {
                bad.push(format!("{what}: the port is not free again: {e}"));
                break;
            }
        }
        expect!(bad, connect(port, &LOCAL, site.port).is_ok(), "{what}: the new relay does not connect");
    }
    drop(relay);
    finish(bad);
}

#[test]
fn closing_the_relay_does_not_wait_long_for_a_client_that_does_not_read() {
    let Some(link) = link("closing full", None) else { return };
    let site = site(|mut conn| while conn.write_all(&[7; 65536]).is_ok() {});
    let _full = connect(link.relay.port(), &LOCAL, site.port).unwrap();
    // Until every buffer on the way is full, so that the relay is stuck writing.
    let sent = || link.socks.passed.lock().unwrap()[0].down.len();
    let mut before = 0;
    let started = Instant::now();
    while before == 0 || sent() > before {
        before = sent();
        std::thread::sleep(Duration::from_millis(700));
        assert!(started.elapsed() < WAIT, "still flowing");
    }

    let started = Instant::now();
    drop(link.relay);

    assert!(started.elapsed() < Duration::from_millis(1800), "closing took {:?}", started.elapsed());
}

#[test]
fn a_taken_port_is_an_error() {
    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let result = Relay::start(taken.local_addr().unwrap().port(), KEY, 8, 9).map(|r| r.port());
    let start = "cannot listen on a local port: ";
    // The system's own words follow.
    assert!(result.as_ref().is_err_and(|e| e.starts_with(start) && e.len() > start.len()), "{result:?}");
}
