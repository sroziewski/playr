//! `playr::via`: playing through the user's own server. A copy of this test binary named `ssh`
//! (named by `PLAYR_SSH`) stands in for ssh: it logs its arguments and, as a tunnel, is a SOCKS
//! server that takes every connection to a server on this computer. Nothing here reaches the
//! network: the names end in `.invalid`, which no name server knows.
//!
//! Whether via is on belongs to the whole process, so every test that turns it on runs its body
//! in a fresh copy of this test binary with a private data folder.

mod common;
mod own_ip;
mod relay_python;

use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::http::RadioServer;
use common::{finish, fixture_bytes};
use playr::via::{self, Server, ssh_args, ssh_failure};
use serde_json::{Value, json};

const CHILD: &str = "PLAYR_TEST_CHILD";
const DIR: &str = "PLAYR_TEST_DIR";
const HOST: &str = "server.invalid";
/// For a program to start, less than playr waits for it (25 s).
const STARTS: Duration = Duration::from_secs(20);
/// What is done at once may take on a busy computer; far less than the wait it cuts short.
const AT_ONCE: Duration = Duration::from_secs(5);
/// For a killed program to be gone and a closed port to be free.
const GONE: Duration = Duration::from_secs(20);
const VIA: &str = "cannot connect via tester@server.invalid:2222: ";

fn fresh_dir(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("playr via").join(test);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

fn key_file(dir: &Path) -> String {
    let key = dir.join("test key");
    std::fs::write(&key, "SYNTHETIC-KEY-CONTENT").unwrap();
    key.to_str().unwrap().to_string()
}

fn server_at(host: &str) -> Server {
    Server { host: host.into(), port: 2222, user: "tester".into(), key: key_file(&test_dir()), encrypt: false }
}

fn encrypted_at(host: &str) -> Server {
    Server { encrypt: true, ..server_at(host) }
}

fn exe_name(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

/// Held for writing by a test that no other may run beside.
static BESIDE: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Runs `test` alone in a copy of this binary with a private data folder and the fakes.
/// True in that copy.
fn in_child(test: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let _beside = BESIDE.read().unwrap_or_else(|e| e.into_inner());
    run_child(test)
}

/// [`in_child`] with no other test beside it: for one that frees its port and then looks at it or
/// takes it again, which meanwhile the system may have given to another test's program.
fn in_child_without_others(test: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let _alone = BESIDE.write().unwrap_or_else(|e| e.into_inner());
    run_child(test)
}

fn run_child(test: &str) -> bool {
    let dir = fresh_dir(test);
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["ssh", "yt-dlp"] {
        let copy = bin.join(exe_name(name));
        std::fs::copy(std::env::current_exe().unwrap(), &copy).expect("copy the test binary");
        // Windows checks a new program before its first run, which takes seconds on a busy
        // computer; a test that measures time is not to wait for that.
        let checked = Command::new(&copy).arg("--list").output().expect("start the copy");
        assert!(checked.status.success());
    }
    let data: OsString = dir.join("appdata").into();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env(DIR, &dir)
        .env("LOCALAPPDATA", &data)
        .env("XDG_DATA_HOME", &data)
        .env("XDG_CONFIG_HOME", &data)
        .env("HOME", &data)
        .env(relay_python::PATH_ENV, std::env::var_os("PATH").unwrap_or_default())
        // No real yt-dlp or ssh can be found, only the fakes.
        .env("PATH", &bin)
        .env("PLAYR_SSH", bin.join(exe_name("ssh")))
        .env("PLAYR_YTDLP", bin.join(exe_name("yt-dlp")));
    for proxy in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy"] {
        command.env_remove(proxy);
    }
    let out = command.output().expect("start the child test");
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{test} failed in the child process:\n{stdout}\n{stderr}");
    assert!(stdout.contains("test result: ok. 1 passed"), "{test} did not run in the child process:\n{stdout}");
    false
}

fn test_dir() -> PathBuf {
    PathBuf::from(std::env::var_os(DIR).expect("PLAYR_TEST_DIR"))
}

fn bin() -> PathBuf {
    test_dir().join("bin")
}

/// How the fakes behave from now on: `ssh` is "refuse", "hang", "tunnel" (to `origin`) or "slow
/// tunnel" (one that opens once there is a file `go`).
fn script(ssh: &str, origin: u16, yt_dlp_error: Option<&str>) {
    std::fs::write(bin().join("fake.json"), json!({ "ssh": ssh, "origin": origin, "error": yt_dlp_error }).to_string()).unwrap();
}

/// A tunnel, and a yt-dlp that answers a run by its last argument; with `wait`, once there is a
/// file `go`.
fn script_answers(answers: &Value, wait: bool) {
    std::fs::write(bin().join("fake.json"), json!({ "ssh": "tunnel", "origin": 0, "answers": answers, "wait": wait }).to_string()).unwrap();
}

/// An ssh that runs the server's helper: `helper` is "answers" (asks for the key and says it
/// listens, without Python), "waits" (the same once there is a file `go`), or "says", which
/// prints `out` and `err` and then ends or, with `stays`, waits for the end of its input.
fn script_helper(helper: Value) {
    std::fs::write(bin().join("fake.json"), json!({ "ssh": "helper", "helper": helper }).to_string()).unwrap();
}

/// An ssh that runs the real helper with `python` and takes connections to where they want to go.
fn script_real_helper(python: &relay_python::Python, yt_dlp_error: Option<&str>) {
    let command = python.helper_with_site(&test_dir().join("server config"), &test_dir());
    let args: Vec<&str> = command.get_args().map(|a| a.to_str().unwrap()).collect();
    let env: Vec<[&str; 2]> = command.get_envs().map(|(k, v)| [k.to_str().unwrap(), v.unwrap().to_str().unwrap()]).collect();
    let script = json!({ "ssh": "real helper", "program": python.program.to_str().unwrap(), "args": args, "env": env, "error": yt_dlp_error });
    std::fs::write(bin().join("fake.json"), script.to_string()).unwrap();
}

fn go() {
    std::fs::write(bin().join("go"), "").unwrap();
}

/// The lines a fake logged, as JSON arrays: `["start", args...]` and `["connect", target]`.
fn logged(name: &str, kind: &str) -> Vec<Vec<String>> {
    std::fs::read_to_string(bin().join(format!("{name}.log")))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str::<Vec<String>>(l).expect("a log line"))
        .filter(|l| l[0] == kind)
        .map(|l| l[1..].to_vec())
        .collect()
}

fn ssh_starts() -> usize {
    logged("ssh", "start").len()
}

fn no_abort() -> AtomicBool {
    AtomicBool::new(false)
}

fn proxy_port() -> u16 {
    via::proxy_url().expect("via is on").rsplit_once(':').unwrap().1.parse().unwrap()
}

fn listens(port: u16) -> bool {
    TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), Duration::from_millis(500)).is_ok()
}

fn wait_until(what: &str, timeout: Duration, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < timeout, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---------------------------------------------------------------------------------------------
// The fakes.

#[cfg(windows)]
#[used]
#[unsafe(link_section = ".CRT$XCU")]
static FAKE_HOOK: extern "C" fn() = act_as_a_fake;

#[cfg(target_os = "linux")]
#[used]
#[unsafe(link_section = ".init_array")]
static FAKE_HOOK: extern "C" fn() = act_as_a_fake;

/// Runs before the test harness: a copy named ssh or yt-dlp with a `fake.json` beside it acts
/// as that program and exits.
#[cfg(any(windows, target_os = "linux"))]
extern "C" fn act_as_a_fake() {
    let Ok(exe) = std::env::current_exe() else { return };
    let name = exe.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
    if name != "ssh" && name != "yt-dlp" {
        return;
    }
    let dir = exe.parent().expect("folder").to_path_buf();
    let Ok(text) = std::fs::read_to_string(dir.join("fake.json")) else { return };
    let script: Value = serde_json::from_str(&text).expect("fake.json");
    let log = dir.join(format!("{name}.log"));
    let args: Vec<String> = std::env::args().skip(1).collect();
    write_log(&log, "arguments", &args);
    if name == "yt-dlp" && script["reads"] == json!(false) {
        std::thread::sleep(Duration::from_secs(60));
        std::process::exit(1);
    }
    let args = if name == "ssh" { args } else { common::ytdlp_request() };
    write_log(&log, "start", &args);
    if name == "yt-dlp" {
        // What is left, when the target did not come this way; its end, when it did.
        write_log(&log, "input", &[std::io::read_to_string(std::io::stdin()).unwrap_or_else(|e| e.to_string())]);
        if let Some(at) = args.iter().position(|a| a == "--cookies") {
            write_log(&log, "cookies", &[std::fs::read_to_string(&args[at + 1]).expect("the cookies file")]);
        }
        while script["wait"] == json!(true) && !dir.join("go").exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Some(answer) = args.last().and_then(|last| script["answers"].get(last)) {
            println!("{answer}");
            std::process::exit(0);
        }
        if let Some(bytes) = script["error bytes"].as_array() {
            let bytes: Vec<u8> = bytes.iter().map(|b| b.as_u64().unwrap() as u8).collect();
            std::io::stderr().write_all(&bytes).unwrap();
            std::process::exit(1);
        }
        if let Some(error) = script["error"].as_str() {
            eprintln!("{error}");
            std::process::exit(1);
        }
        println!("answer");
        std::process::exit(0);
    }
    match script["ssh"].as_str() {
        Some("refuse") => {
            eprintln!("tester@server.invalid: Permission denied (publickey).");
            std::process::exit(255);
        }
        Some("hang") => {}
        Some("helper") => act_as_the_helper(&script["helper"], &dir, &log),
        Some("real helper") => run_the_real_helper(&script, &args, &dir, log),
        _ => {
            let started = Instant::now();
            while script["ssh"] == json!("slow tunnel") && !dir.join("go").exists() {
                // The test that started it is gone.
                if started.elapsed() > Duration::from_secs(60) {
                    std::process::exit(255);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let at = args.iter().position(|a| a == "-D").expect("-D") + 1;
            let listener = TcpListener::bind(args[at].as_str()).expect("listen");
            let origin = script["origin"].as_u64().unwrap_or(0) as u16;
            let die = dir.join("die");
            std::thread::spawn(move || {
                while std::fs::remove_file(&die).is_err() {
                    std::thread::sleep(Duration::from_millis(50));
                }
                std::process::exit(255);
            });
            std::thread::spawn(move || {
                for conn in listener.incoming().flatten() {
                    let log = log.clone();
                    std::thread::spawn(move || socks(conn, origin, &log));
                }
            });
        }
    }
    // As `cat` on the server: until playr's end of the pipe closes.
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
    std::process::exit(0);
}

/// Where the helper that is not the real one says it listens.
const HELPER_PORT: u16 = 4711;

/// Logs the id and the key it is given as `["helper", id, key]`.
fn act_as_the_helper(helper: &Value, dir: &Path, log: &Path) {
    if helper["kind"] == json!("says") {
        print!("{}", helper["out"].as_str().unwrap_or(""));
        eprint!("{}", helper["err"].as_str().unwrap_or(""));
        let _ = std::io::stdout().flush();
        if helper["stays"] == json!(true) {
            return;
        }
        std::process::exit(1);
    }
    let mut input = std::io::stdin().lock();
    fn line(input: &mut impl std::io::BufRead) -> String {
        let mut line = String::new();
        input.read_line(&mut line).expect("a line");
        line.trim_end().to_string()
    }
    let size: usize = line(&mut input).parse().expect("the length of the source");
    input.read_exact(&mut vec![0; size]).expect("the source");
    let id = line(&mut input);
    println!("playr-relay need");
    let key = line(&mut input);
    write_log(log, "helper", &[id, key]);
    let die = dir.join("die");
    std::thread::spawn(move || {
        while std::fs::remove_file(&die).is_err() {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::process::exit(255);
    });
    while helper["kind"] == json!("waits") && !dir.join("go").exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    println!("playr-relay port {HELPER_PORT}");
}

fn run_the_real_helper(script: &Value, args: &[String], dir: &Path, log: PathBuf) {
    let at = args.iter().position(|a| a == "-D").expect("-D") + 1;
    let listener = TcpListener::bind(args[at].as_str()).expect("listen");
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let log = log.clone();
            std::thread::spawn(move || socks(conn, AS_ASKED, &log));
        }
    });
    let python = Arc::new(std::sync::Mutex::new(None::<std::process::Child>));
    let (die, to_kill) = (dir.join("die"), python.clone());
    std::thread::spawn(move || {
        while std::fs::remove_file(&die).is_err() {
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Some(python) = to_kill.lock().unwrap().as_mut() {
            let _ = python.kill();
        }
        std::process::exit(255);
    });
    // Without encryption there is no helper.
    if args.last().is_some_and(|a| a == "cat") {
        return;
    }
    let mut command = Command::new(script["program"].as_str().unwrap());
    command.args(script["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()));
    for pair in script["env"].as_array().unwrap() {
        command.env(pair[0].as_str().unwrap(), pair[1].as_str().unwrap());
    }
    *python.lock().unwrap() = Some(command.spawn().expect("run Python"));
    loop {
        std::thread::sleep(Duration::from_millis(20));
        if let Some(status) = python.lock().unwrap().as_mut().unwrap().try_wait().expect("Python's end") {
            std::process::exit(status.code().unwrap_or(1));
        }
    }
}

/// For [`socks`]: to the port that is asked for, not to one server.
const AS_ASKED: u16 = u16::MAX;

fn write_log(path: &Path, kind: &str, rest: &[String]) {
    let line: Vec<&str> = std::iter::once(kind).chain(rest.iter().map(String::as_str)).collect();
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    file.write_all(format!("{}\n", json!(line)).as_bytes()).unwrap();
}

/// One SOCKS5 connection: logs where it wants to go and takes it to `origin`.
fn socks(mut conn: TcpStream, origin: u16, log: &Path) -> Option<()> {
    let mut take = |n: usize| -> Option<Vec<u8>> {
        let mut bytes = vec![0; n];
        conn.read_exact(&mut bytes).ok()?;
        Some(bytes)
    };
    let methods = take(2)?[1];
    take(methods.into())?;
    conn.write_all(&[5, 0]).ok()?;
    let mut take = |n: usize| -> Option<Vec<u8>> {
        let mut bytes = vec![0; n];
        conn.read_exact(&mut bytes).ok()?;
        Some(bytes)
    };
    let host = match take(4)?[3] {
        // A name: it is looked up on the server, not here.
        3 => {
            let len = take(1)?[0];
            String::from_utf8(take(len.into())?).ok()?
        }
        1 => format!("{:?}", take(4)?),
        _ => format!("{:?}", take(16)?),
    };
    let port = take(2)?;
    let asked = u16::from_be_bytes([port[0], port[1]]);
    write_log(log, "connect", &[format!("{host}:{asked}")]);
    let origin = if origin == AS_ASKED { asked } else { origin };
    let mut out = TcpStream::connect((Ipv4Addr::LOCALHOST, origin)).ok()?;
    conn.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).ok()?;
    let (mut from, mut to) = (conn.try_clone().ok()?, out.try_clone().ok()?);
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut from, &mut to);
        let _ = to.shutdown(std::net::Shutdown::Write);
    });
    let _ = std::io::copy(&mut out, &mut conn);
    let _ = conn.shutdown(std::net::Shutdown::Both);
    Some(())
}

fn port_of(url: &str) -> u16 {
    url.rsplit_once(':').unwrap().1.split('/').next().unwrap().parse().unwrap()
}

fn radio() -> (RadioServer, u16) {
    let server = RadioServer::start(fixture_bytes("radio.mp3"));
    let port = port_of(&server.url("/"));
    (server, port)
}

// ---------------------------------------------------------------------------------------------
// Pure rules.

#[test]
fn the_fields_are_trimmed_and_anything_ssh_could_take_for_something_else_is_refused() {
    let dir = fresh_dir("fields");
    let key = key_file(&dir);
    let good = Server { host: HOST.into(), port: 2222, user: "tester".into(), key: key.clone(), encrypt: false };
    let quoted = format!(" \"{key}\" ");
    let missing = dir.join("no key").to_str().unwrap().to_string();
    let folder = dir.to_str().unwrap().to_string();
    let host = || Err("enter a valid host".to_string());
    let user = || Err("enter a valid user name".to_string());
    let port = || Err("the port must be a number from 1 to 65535".to_string());
    let no_key = || Err("choose a private key file that exists".to_string());
    let at_port = |port: u16| Ok(Server { port, ..good.clone() });
    let cases: Vec<([&str; 4], Result<Server, String>)> = vec![
        ([HOST, "2222", "tester", &key], Ok(good.clone())),
        ([" server.invalid\t", " 2222 ", "\ttester ", &quoted], Ok(good.clone())),
        ([HOST, "1", "tester", &key], at_port(1)),
        ([HOST, "65535", "tester", &key], at_port(65535)),
        (["", "2222", "tester", &key], host()),
        (["  ", "2222", "tester", &key], host()),
        (["-oProxyCommand=x", "2222", "tester", &key], host()),
        (["a b", "2222", "tester", &key], host()),
        (["a\tb", "2222", "tester", &key], host()),
        (["a\u{7}b", "2222", "tester", &key], host()),
        (["x@server.invalid", "2222", "tester", &key], host()),
        ([HOST, "2222", "", &key], user()),
        ([HOST, "2222", "   ", &key], user()),
        ([HOST, "2222", "-l", &key], user()),
        ([HOST, "2222", "te ster", &key], user()),
        ([HOST, "2222", "te\nster", &key], user()),
        ([HOST, "2222", "te\u{0}ster", &key], user()),
        ([HOST, "2222", "tester@other", &key], user()),
        ([HOST, "0", "tester", &key], port()),
        ([HOST, "65536", "tester", &key], port()),
        ([HOST, "-1", "tester", &key], port()),
        ([HOST, "", "tester", &key], port()),
        ([HOST, "22x", "tester", &key], port()),
        ([HOST, "2222", "tester", ""], no_key()),
        ([HOST, "2222", "tester", "\"\""], no_key()),
        ([HOST, "2222", "tester", &missing], no_key()),
        ([HOST, "2222", "tester", &folder], no_key()),
    ];
    let mut bad = Vec::new();
    for ([host, port, user, key], expected) in cases {
        for encrypt in [false, true] {
            let actual = Server::from_fields(host, port, user, key, encrypt);
            let expected = expected.clone().map(|s| Server { encrypt, ..s });
            expect!(bad, actual == expected, "from_fields({host:?}, {port:?}, {user:?}, {key:?}, {encrypt}) = {actual:?}\n    expected {expected:?}");
        }
    }
    finish(bad);
    assert_eq!(good.label(), "tester@server.invalid:2222");
}

#[test]
fn the_ssh_arguments_open_a_local_socks_port_and_run_cat() {
    let server = Server { host: HOST.into(), port: 2222, user: "tester".into(), key: "my key".into(), encrypt: false };

    let args = ssh_args(&server, 5071, Path::new("a folder/known hosts"));

    let expected = ["-F", "none", "-T", "-D", "127.0.0.1:5071", "-p", "2222"];
    let tail = ["--", "tester@server.invalid", "cat"];
    assert_eq!(args[..expected.len()], expected, "{args:?}");
    assert_eq!(args[args.len() - 3..], tail, "{args:?}");
    let options = &args[expected.len()..args.len() - 3];
    assert!(options.chunks(2).all(|c| c.len() == 2 && c[0] == "-o"), "{options:?}");
    for option in [
        "IdentityFile=\"my key\"",
        "BatchMode=yes",
        "IdentitiesOnly=yes",
        "ExitOnForwardFailure=yes",
        "StrictHostKeyChecking=accept-new",
        "UserKnownHostsFile=\"a folder/known hosts\"",
    ] {
        assert_eq!(options.iter().filter(|o| *o == option).count(), 1, "{option} in {options:?}");
    }
    assert!(!args.iter().any(|a| a == "-N"), "{args:?}");
}

#[test]
fn paths_are_written_as_ssh_reads_them() {
    // (path, for IdentityFile and UserKnownHostsFile)
    let mut cases = vec![("a/k", "a/k"), ("a b/k", "\"a b/k\""), ("100%/k%d", "100%%/k%%d"), ("5 %/k", "\"5 %%/k\"")];
    if cfg!(windows) {
        cases.extend([("C:\\a\\k", "C:/a/k"), ("C:\\a b\\100%\\k", "\"C:/a b/100%%/k\"")]);
    } else {
        cases.push(("a\\k", "a\\k"));
    }
    let mut bad = Vec::new();
    for (path, expected) in cases {
        let server = Server { host: HOST.into(), port: 2222, user: "tester".into(), key: path.into(), encrypt: false };
        let args = ssh_args(&server, 5071, Path::new(path));
        for option in ["IdentityFile", "UserKnownHostsFile"] {
            let option = format!("{option}={expected}");
            expect!(bad, args.contains(&option), "{path}: {args:?}, expected {option}");
        }
    }
    finish(bad);
}

/// Every ssh found on this computer.
fn real_sshs() -> Vec<PathBuf> {
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let mut found: Vec<PathBuf> = [
        var("SystemRoot").map(|d| d.join("System32").join("OpenSSH").join("ssh.exe")),
        var("ProgramFiles").map(|d| d.join("Git").join("usr").join("bin").join("ssh.exe")),
        Some(PathBuf::from("/usr/bin/ssh")),
    ]
    .into_iter()
    .flatten()
    .filter(|p| p.is_file())
    .collect();
    found.dedup();
    found
}

/// What `ssh -G` makes of the arguments for a server whose key and known hosts are in a folder
/// `name`: its output and what it complained about. It prints the settings and connects nowhere.
fn parsed_by(ssh: &Path, name: &str) -> (Vec<String>, String, String) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("playr-real-ssh").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let key = dir.join("key");
    std::fs::write(&key, "SYNTHETIC-KEY-CONTENT").unwrap();
    let server = Server { host: HOST.into(), port: 2222, user: "tester".into(), key: key.to_str().unwrap().into(), encrypt: false };
    let out = Command::new(ssh)
        .arg("-G")
        .args(ssh_args(&server, 5071, &dir.join("hosts")))
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run ssh -G");
    let lines = String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect();
    let folder = dir.to_str().unwrap().replace('\\', if cfg!(windows) { "/" } else { "\\" });
    (lines, String::from_utf8_lossy(&out.stderr).into_owned(), folder)
}

#[test]
fn the_real_ssh_understands_the_arguments() {
    let mut bad = Vec::new();
    for ssh in real_sshs() {
        for name in ["plain", "with a space"] {
            let (lines, complaint, folder) = parsed_by(&ssh, name);
            for expected in [
                "user tester".to_string(),
                "hostname server.invalid".into(),
                "port 2222".into(),
                "batchmode yes".into(),
                "identitiesonly yes".into(),
                "exitonforwardfailure yes".into(),
                "stricthostkeychecking accept-new".into(),
                "dynamicforward [127.0.0.1]:5071".into(),
                format!("identityfile {folder}/key"),
                format!("userknownhostsfile {folder}/hosts"),
            ] {
                expect!(bad, lines.contains(&expected), "{} {name}: no line {expected:?}; it said {complaint:?}", ssh.display());
            }
            expect!(bad, complaint.is_empty(), "{} {name}: {complaint}", ssh.display());
        }
    }
    finish(bad);
}

#[test]
fn the_real_ssh_finds_a_key_in_a_folder_with_a_percent_sign() {
    let mut bad = Vec::new();
    for ssh in real_sshs() {
        let (lines, complaint, folder) = parsed_by(&ssh, "100%x");
        // ssh prints the key's path before it fills in placeholders, so doubled or not.
        let key = format!("identityfile {folder}/key");
        let found = lines.iter().any(|l| *l == key || *l == key.replace('%', "%%"));
        expect!(bad, found, "{}: the key is not used: {complaint}", ssh.display());
        let hosts = format!("userknownhostsfile {folder}/hosts");
        expect!(bad, lines.contains(&hosts), "{}: no line {hosts:?}", ssh.display());
    }
    finish(bad);
}

/// Without `PLAYR_SSH`, the ssh of Windows comes before the one on the path.
#[test]
#[cfg(windows)]
fn the_ssh_of_windows_comes_before_the_one_on_the_path() {
    if !in_child("the_ssh_of_windows_comes_before_the_one_on_the_path") {
        return;
    }
    let windows = test_dir().join("Windows");
    let own = windows.join("System32").join("OpenSSH");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::copy(bin().join("ssh.exe"), own.join("ssh.exe")).unwrap();
    script("refuse", 0, None);
    std::fs::copy(bin().join("fake.json"), own.join("fake.json")).unwrap();
    via::turn_on(server_at(HOST)).unwrap();
    via::ensure(&no_abort()).expect_err("refused");
    assert_eq!((ssh_starts(), own.join("ssh.log").exists()), (1, false), "PLAYR_SSH wins");

    // The child runs this one test; no other thread reads the environment.
    unsafe {
        std::env::remove_var(via::SSH_ENV);
        std::env::set_var("SystemRoot", &windows);
    }
    via::ensure(&no_abort()).expect_err("refused");

    assert_eq!((ssh_starts(), own.join("ssh.log").exists()), (1, true), "not the one on the path");
}

#[test]
fn what_ssh_says_is_told_in_plain_words() {
    let refused = "the server refused the user name or key (a key with a passphrase does not work here)";
    let changed = "the server's identity has changed since it was first used, so playr did not connect";
    let open_key = "the private key file can be read by other users, so ssh refused it";
    let no_python = "the server has no python3, which encrypting needs: install it there, or untick Encrypt";
    let cases = [
        ("bash: line 1: python3: command not found\n", no_python),
        ("sh: 1: python3: not found\n", no_python),
        ("zsh:1: command not found: python3\n", no_python),
        ("fish: Unknown command: python3\n", no_python),
        ("fish: Unknown command: perl\n", "fish: Unknown command: perl"),
        ("bash: line 1: perl: command not found\n", "bash: line 1: perl: command not found"),
        ("python3 stopped\n", "python3 stopped"),
        ("the key arrived damaged\n", "the key arrived damaged"),
        ("tester@server.invalid: Permission denied (publickey).\n", refused),
        ("PERMISSION DENIED", refused),
        ("@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @\nline two\n", changed),
        ("Host key verification failed.\r\n", changed),
        ("@ WARNING: UNPROTECTED PRIVATE KEY FILE! @\nother\n", open_key),
        ("Load key \"k\": bad permissions\n", open_key),
        ("ssh: connect to host server.invalid port 2222: Connection refused\r\n\r\n", "ssh: connect to host server.invalid port 2222: Connection refused"),
        ("first\nlast reason\nWarning: Permanently added 'x' (ED25519) to the list of known hosts.\n", "last reason"),
        ("Warning: Permanently added 'x' to the list.\n", "ssh stopped without saying why"),
        (" \n", "ssh stopped without saying why"),
        ("", "ssh stopped without saying why"),
    ];
    let mut bad = Vec::new();
    for (said, expected) in cases {
        let actual = ssh_failure(said);
        expect!(bad, actual == expected, "ssh_failure({said:?}) = {actual:?}, expected {expected:?}");
    }
    finish(bad);
}

#[test]
fn a_saved_server_is_read_back_and_the_file_holds_the_keys_path_but_not_the_key() {
    let dir = fresh_dir("save");
    let path = dir.join("new folder").join("via.json");
    assert_eq!(via::load(&path), None, "nothing saved yet");
    for encrypt in [false, true, false] {
        let server = Server { host: HOST.into(), port: 2222, user: "tester".into(), key: key_file(&dir), encrypt };

        assert_eq!(via::save(&path, &server), Ok(()));

        assert_eq!(via::load(&path), Some(server));
        let text = std::fs::read_to_string(&path).unwrap();
        let keys: Vec<String> = serde_json::from_str::<serde_json::Map<String, Value>>(&text).unwrap().keys().cloned().collect();
        assert_eq!(keys, ["encrypt", "host", "key", "port", "user"]);
        assert!(!text.contains("SYNTHETIC-KEY-CONTENT"), "{text}");
    }
}

#[test]
fn settings_without_a_usable_encrypt_count_as_on() {
    let path = fresh_dir("old settings").join("via.json");
    let mut bad = Vec::new();
    for (encrypt, expected) in [(None, true), (Some(json!(null)), true), (Some(json!("no")), true), (Some(json!(0)), true), (Some(json!(true)), true), (Some(json!(false)), false)] {
        let mut settings = json!({ "host": "h1", "port": 2, "user": "u3", "key": "k4" });
        if let Some(encrypt) = &encrypt {
            settings["encrypt"] = encrypt.clone();
        }
        std::fs::write(&path, settings.to_string()).unwrap();
        let actual = via::load(&path);
        let expected = Some(Server { host: "h1".into(), port: 2, user: "u3".into(), key: "k4".into(), encrypt: expected });
        expect!(bad, actual == expected, "{settings}: {actual:?}");
    }
    finish(bad);
}

#[test]
fn with_encryption_only_the_command_of_the_ssh_arguments_differs() {
    let plain = Server { host: HOST.into(), port: 2222, user: "tester".into(), key: "my key".into(), encrypt: false };
    let mut expected = ssh_args(&plain, 5071, Path::new("known hosts"));
    // Read by a shell there: the program is one argument of python3.
    *expected.last_mut().unwrap() = "python3 -c 'import sys;r=sys.stdin.buffer;exec(r.read(int(r.readline())))'".into();

    let args = ssh_args(&Server { encrypt: true, ..plain }, 5071, Path::new("known hosts"));

    assert_eq!(args, expected);
}

#[test]
fn a_broken_settings_file_is_no_server() {
    let dir = fresh_dir("broken");
    let path = dir.join("via.json");
    let whole = json!({ "host": "h1", "port": 2, "user": "u3", "key": "k4" });
    let mut cases = vec!["".to_string(), "{".into(), "[]".into(), "null".into()];
    for field in ["host", "port", "user", "key"] {
        let mut without = whole.clone();
        without.as_object_mut().unwrap().remove(field);
        cases.push(without.to_string());
        let mut wrong = whole.clone();
        wrong[field] = if field == "port" { json!("2") } else { json!(7) };
        cases.push(wrong.to_string());
    }
    for port in [json!(0), json!(65536), json!(-1)] {
        let mut wrong = whole.clone();
        wrong["port"] = port;
        cases.push(wrong.to_string());
    }
    let mut bad = Vec::new();
    for text in cases {
        std::fs::write(&path, &text).unwrap();
        let actual = via::load(&path);
        expect!(bad, actual.is_none(), "load({text}) = {actual:?}, expected None");
    }
    std::fs::write(&path, whole.to_string()).unwrap();
    assert_eq!(via::load(&path), Some(Server { host: "h1".into(), port: 2, user: "u3".into(), key: "k4".into(), encrypt: true }));
    finish(bad);
}

#[test]
fn every_client_checks_certificates_against_the_system_store() {
    for https_only in [false, true] {
        for (what, agent) in [("agent_with", playr::dash::agent_with(https_only)), ("agent_direct", playr::dash::agent_direct(https_only))] {
            let tls = agent.config().tls_config();
            assert!(matches!(tls.root_certs(), ureq::tls::RootCerts::PlatformVerifier), "{what}({https_only}): {:?}", tls.root_certs());
            assert!(!tls.disable_verification(), "{what}({https_only}) does not check certificates");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The proxy.

#[test]
fn the_proxy_is_there_only_while_via_is_on() {
    if !in_child("the_proxy_is_there_only_while_via_is_on") {
        return;
    }
    script("refuse", 0, None);
    assert_eq!((via::is_on(), via::server(), via::proxy_url(), via::proxy().is_none()), (false, None, None, true));
    assert_eq!(via::ensure(&no_abort()), Ok(()));
    assert!(playr::dash::agent_with(false).config().proxy().is_none());

    via::turn_on(server_at(HOST)).unwrap();

    let port = proxy_port();
    assert_ne!(port, 0);
    assert_eq!(via::proxy_url(), Some(format!("socks5h://127.0.0.1:{port}")));
    assert_eq!((via::is_on(), via::server()), (true, Some(server_at(HOST))));
    for https_only in [false, true] {
        let agent = playr::dash::agent_with(https_only);
        let proxy = agent.config().proxy().expect("agent_with goes via the server");
        assert_eq!((proxy.protocol(), proxy.host(), proxy.port()), (ureq::ProxyProtocol::Socks5h, "127.0.0.1", port));
        assert!(!proxy.resolve_target(), "names must be looked up on the server");
        assert!(playr::dash::agent_direct(https_only).config().proxy().is_none(), "agent_direct");
    }

    via::turn_off();
    assert_eq!((via::is_on(), via::proxy_url(), via::proxy().is_none()), (false, None, true));
    via::turn_on(server_at(HOST)).unwrap();
    assert_eq!(proxy_port(), port, "one port for the whole run");
    assert_eq!(ssh_starts(), 0, "turning on opens nothing by itself");
}

fn is_direct(url: &str) -> bool {
    via::proxy().expect("via is on").is_no_proxy(&url.parse().unwrap())
}

#[test]
fn addresses_on_this_computer_are_not_proxied_and_all_others_are() {
    if !in_child("addresses_on_this_computer_are_not_proxied_and_all_others_are") {
        return;
    }
    via::turn_on(server_at(HOST)).unwrap();
    let cases = [
        ("http://localhost/a", true),
        ("http://LocalHost:80/a", true),
        ("http://sub.localhost/a", true),
        ("http://127.0.0.1:81/a", true),
        ("http://[::1]:82/a", true),
        // Fails at the server rather than go out directly.
        ("http://127.9.8.7/a", false),
        ("https://radio.invalid/a", false),
        ("http://localhost.invalid/a", false),
        ("http://notlocalhost/a", false),
        ("http://12.7.0.1/a", false),
        ("http://192.0.2.1/a", false),
        ("http://[2001:db8::1]/a", false),
    ];
    let mut bad = Vec::new();
    for (url, expected) in cases {
        let actual = is_direct(url);
        expect!(bad, actual == expected, "{url}: direct {actual}, expected {expected}");
    }
    finish(bad);
}

/// Such a name can be anywhere on the internet.
#[test]
fn a_host_name_that_starts_like_a_loopback_address_is_proxied() {
    if !in_child("a_host_name_that_starts_like_a_loopback_address_is_proxied") {
        return;
    }
    via::turn_on(server_at(HOST)).unwrap();
    assert!(!playr::privacy::is_loopback("http://127.0.0.1.radio.invalid/a"));

    assert!(!is_direct("http://127.0.0.1.radio.invalid/a"), "this name would be fetched directly, past the server");
    assert!(!is_direct("http://127.radio.invalid/a"), "this name would be fetched directly, past the server");
}

#[test]
fn a_request_goes_through_the_tunnel_by_name_and_one_to_this_computer_does_not() {
    if !in_child("a_request_goes_through_the_tunnel_by_name_and_one_to_this_computer_does_not") {
        return;
    }
    let (server, port) = radio();
    script("tunnel", port, None);
    via::turn_on(server_at(HOST)).unwrap();
    via::ensure(&no_abort()).unwrap();

    let body = |url: &str| playr::dash::agent_with(false).get(url).call().unwrap().body_mut().read_to_vec().unwrap();
    assert!(body("http://radio.invalid/plain.mp3") == fixture_bytes("radio.mp3"));
    assert_eq!(logged("ssh", "connect"), [["radio.invalid:80"]]);

    assert!(body(&server.url("/plain.mp3")) == fixture_bytes("radio.mp3"));
    assert_eq!(logged("ssh", "connect").len(), 1, "an address on this computer went through the tunnel");
    assert!(playr::dash::agent_direct(false).get(server.url("/plain.mp3")).call().is_ok());
    assert!(playr::dash::agent_direct(false).get("http://account.invalid/").call().is_err());
    assert_eq!(logged("ssh", "connect").len(), 1, "a request to an account went through the tunnel");
}

// ---------------------------------------------------------------------------------------------
// The tunnel.

#[test]
fn the_tunnel_is_kept_while_it_lives_and_reopened_on_the_same_port_when_it_died_or_for_another_server() {
    if !in_child("the_tunnel_is_kept_while_it_lives_and_reopened_on_the_same_port_when_it_died_or_for_another_server") {
        return;
    }
    let (_server, origin) = radio();
    script("tunnel", origin, None);
    let first = server_at(HOST);
    via::turn_on(first.clone()).unwrap();
    let port = proxy_port();

    via::ensure(&no_abort()).unwrap();
    via::ensure(&no_abort()).unwrap();
    let started = logged("ssh", "start");
    assert_eq!(started.len(), 1, "a living tunnel is used again");
    let known_hosts = playr::youtube::data_dir().unwrap().join("ssh_known_hosts");
    assert_eq!(started[0], ssh_args(&first, port, &known_hosts));

    // As when the network drops: ssh ends by itself.
    kill_fake_ssh();
    wait_until("the fake ssh to end", Duration::from_secs(5), || !listens(port));
    via::ensure(&no_abort()).unwrap();
    assert_eq!((ssh_starts(), proxy_port(), listens(port)), (2, port, true), "a dead tunnel is opened again");

    let other = server_at("other.invalid");
    via::turn_on(other.clone()).unwrap();
    via::ensure(&no_abort()).unwrap();
    let started = logged("ssh", "start");
    assert_eq!((started.len(), proxy_port()), (3, port));
    assert_eq!(started[2], ssh_args(&other, port, &known_hosts));

    via::turn_off();
    wait_until("turning off to end ssh", Duration::from_secs(5), || !listens(port));
    via::ensure(&no_abort()).unwrap();
    assert_eq!(ssh_starts(), 3, "nothing opens while via is off");
}

/// Ends the fake ssh of this test.
fn kill_fake_ssh() {
    std::fs::write(bin().join("die"), "").unwrap();
}

#[test]
fn a_tunnel_that_cannot_open_says_via_which_server_and_why() {
    if !in_child("a_tunnel_that_cannot_open_says_via_which_server_and_why") {
        return;
    }
    script("refuse", 0, None);
    via::turn_on(server_at(HOST)).unwrap();

    let refused = via::ensure(&no_abort());

    let why = "the server refused the user name or key (a key with a passphrase does not work here)";
    assert_eq!(refused, Err(format!("{VIA}{why}")));
    assert_eq!(via::ensure_for("https://radio.invalid/a", &no_abort()), Err(format!("{VIA}{why}")));
    assert_eq!(ssh_starts(), 2);
    for url in ["http://127.0.0.1:9/a", "http://localhost/a", "http://[::1]/a"] {
        assert_eq!(via::ensure_for(url, &no_abort()), Ok(()), "{url}");
    }
    assert_eq!(ssh_starts(), 2, "no tunnel is needed on this computer");
}

#[test]
fn cancelling_while_connecting_is_prompt_and_leaves_no_ssh() {
    if !in_child("cancelling_while_connecting_is_prompt_and_leaves_no_ssh") {
        return;
    }
    script("hang", 0, None);
    via::turn_on(server_at(HOST)).unwrap();
    let abort = Arc::new(no_abort());
    let set = abort.clone();
    let setter = std::thread::spawn(move || {
        wait_until("ssh to start", STARTS, || ssh_starts() == 1);
        std::thread::sleep(Duration::from_millis(300));
        set.store(true, Ordering::Relaxed);
        Instant::now()
    });

    let result = via::ensure(&abort);

    let took = setter.join().unwrap().elapsed();
    assert_eq!(result, Err(format!("{VIA}cancelled")));
    assert!(took < AT_ONCE, "cancelling took {took:?}");
    let exe = bin().join(exe_name("ssh"));
    // A running program's file cannot be deleted on Windows.
    if cfg!(windows) {
        wait_until("the cancelled ssh to be gone", GONE,|| std::fs::remove_file(&exe).is_ok());
    }
}

/// Fails while the fake ssh runs: on Windows a running program's file cannot be deleted.
fn assert_no_ssh_runs() {
    if cfg!(windows) {
        let exe = bin().join(exe_name("ssh"));
        wait_until("ssh to be gone", GONE,|| std::fs::remove_file(&exe).is_ok());
    }
}

#[test]
fn turning_off_while_connecting_leaves_no_tunnel_and_no_ssh() {
    if !in_child("turning_off_while_connecting_leaves_no_tunnel_and_no_ssh") {
        return;
    }
    script("hang", 0, None);
    via::turn_on(server_at(HOST)).unwrap();
    let connecting = std::thread::spawn(|| via::ensure(&no_abort()));
    wait_until("ssh to start", STARTS, || ssh_starts() == 1);
    let port = proxy_port();

    via::turn_off();

    let started = Instant::now();
    let result = connecting.join().unwrap();
    assert!(result.is_err(), "{result:?}");
    assert!(started.elapsed() < Duration::from_secs(3), "it went on connecting for {:?}", started.elapsed());
    wait_until("the tunnel to be settled", Duration::from_secs(5), || via::connected() == Some(false));
    assert!(!listens(port));
    assert_no_ssh_runs();
}

#[test]
fn switching_the_server_while_connecting_says_so_and_leaves_no_tunnel_to_the_first() {
    if !in_child("switching_the_server_while_connecting_says_so_and_leaves_no_tunnel_to_the_first") {
        return;
    }
    script("slow tunnel", 0, None);
    via::turn_on(server_at(HOST)).unwrap();
    let connecting = std::thread::spawn(|| via::ensure(&no_abort()));
    wait_until("ssh to start", STARTS, || ssh_starts() == 1);
    let port = proxy_port();

    via::turn_on(server_at("other.invalid")).unwrap();
    go();

    assert_eq!(connecting.join().unwrap(), Err(via::SWITCHED.to_string()));
    assert_eq!((via::connected(), listens(port)), (Some(false), false));
    assert_no_ssh_runs();
}

#[test]
fn waiting_for_another_callers_connection_can_be_cancelled() {
    if !in_child("waiting_for_another_callers_connection_can_be_cancelled") {
        return;
    }
    script("hang", 0, None);
    via::turn_on(server_at(HOST)).unwrap();
    let stop_first = Arc::new(no_abort());
    let stop = stop_first.clone();
    let first = std::thread::spawn(move || via::ensure(&stop));
    wait_until("ssh to start", STARTS, || ssh_starts() == 1);
    assert_eq!(via::connected(), None, "being opened");

    for by_thread in [false, true] {
        let abort = Arc::new(no_abort());
        let waiter = {
            let abort = abort.clone();
            std::thread::spawn(move || {
                if by_thread {
                    via::set_thread_abort(abort);
                    via::ensure(&no_abort())
                } else {
                    via::ensure(&abort)
                }
            })
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(!waiter.is_finished(), "by thread {by_thread}: it did not wait");

        abort.store(true, Ordering::Relaxed);

        let started = Instant::now();
        assert_eq!(waiter.join().unwrap(), Err("cancelled".to_string()), "by thread {by_thread}");
        assert!(started.elapsed() < Duration::from_secs(1), "by thread {by_thread}: {:?}", started.elapsed());
    }
    assert!(!first.is_finished(), "the first caller goes on connecting");
    stop_first.store(true, Ordering::Relaxed);
    assert_eq!(first.join().unwrap(), Err(format!("{VIA}cancelled")));
    assert_eq!(ssh_starts(), 1);
}

#[test]
fn the_threads_abort_also_cancels_its_own_connecting() {
    if !in_child("the_threads_abort_also_cancels_its_own_connecting") {
        return;
    }
    script("hang", 0, None);
    via::turn_on(server_at(HOST)).unwrap();
    let abort = Arc::new(no_abort());
    let set = abort.clone();
    let setter = std::thread::spawn(move || {
        wait_until("ssh to start", STARTS, || ssh_starts() == 1);
        set.store(true, Ordering::Relaxed);
        Instant::now()
    });
    via::set_thread_abort(abort);

    let result = via::ensure_for("https://radio.invalid/a", &no_abort());

    assert_eq!(result, Err(format!("{VIA}cancelled")));
    assert!(setter.join().unwrap().elapsed() < Duration::from_secs(2));
    assert_no_ssh_runs();
}

#[test]
fn another_program_on_the_port_is_never_taken_for_the_tunnel() {
    if !in_child("another_program_on_the_port_is_never_taken_for_the_tunnel") {
        return;
    }
    let (_server, origin) = radio();
    script("tunnel", origin, None);
    via::turn_on(server_at(HOST)).unwrap();
    let taken = proxy_port();
    let foreign = TcpListener::bind((Ipv4Addr::LOCALHOST, taken)).expect("the port is free until the tunnel opens");
    foreign.set_nonblocking(true).unwrap();

    via::ensure(&no_abort()).unwrap();

    let port = proxy_port();
    assert_ne!(port, taken);
    assert_eq!(via::proxy_url(), Some(format!("socks5h://127.0.0.1:{port}")));
    assert_eq!(via::proxy().expect("via is on").port(), port);
    let start = &logged("ssh", "start")[0];
    assert!(start.contains(&format!("127.0.0.1:{port}")), "{start:?}");
    let body = playr::dash::agent_with(false).get("http://radio.invalid/plain.mp3").call().unwrap().body_mut().read_to_vec().unwrap();
    assert!(body == fixture_bytes("radio.mp3"));
    assert!(foreign.accept().is_err(), "something was sent to the other program");
}

// ---------------------------------------------------------------------------------------------
// The tunnel with encryption.

fn key_on_disk() -> String {
    std::fs::read_to_string(playr::via_relay::key_path().unwrap()).unwrap_or_default().trim_end().to_string()
}

fn ssh_port(start: &[String]) -> u16 {
    port_of(&start[start.iter().position(|a| a == "-D").unwrap() + 1])
}

/// What the last `ssh` was to run on the server.
fn last_command() -> String {
    logged("ssh", "start").last().unwrap().last().unwrap().clone()
}

#[test]
fn with_encryption_the_relay_takes_the_port_and_the_helper_gets_the_key_over_the_pipe_alone() {
    if !in_child("with_encryption_the_relay_takes_the_port_and_the_helper_gets_the_key_over_the_pipe_alone") {
        return;
    }
    script_helper(json!({ "kind": "answers" }));
    let server = encrypted_at(HOST);
    via::turn_on(server.clone()).unwrap();
    let port = proxy_port();

    via::ensure(&no_abort()).unwrap();
    via::ensure(&no_abort()).unwrap();

    let started = logged("ssh", "start");
    assert_eq!(started.len(), 1, "a living tunnel is used again");
    let behind = ssh_port(&started[0]);
    assert_ne!(behind, port);
    assert_eq!(started[0], ssh_args(&server, behind, &playr::youtube::data_dir().unwrap().join("ssh_known_hosts")));
    assert_eq!((via::connected(), proxy_port(), listens(port)), (Some(true), port, true));
    let key = key_on_disk();
    assert_eq!(key.len(), 64);
    let bytes: [u8; 32] = std::array::from_fn(|i| u8::from_str_radix(&key[2 * i..2 * i + 2], 16).unwrap());
    let id = playr::via_relay::key_id(&bytes);
    assert_eq!(logged("ssh", "helper"), [[id.clone(), key.clone()]]);
    assert!(!started[0].iter().any(|a| a.contains(&key) || a.contains(&id)), "{:?}", started[0]);

    kill_fake_ssh();
    wait_until("the fake ssh to end", Duration::from_secs(5), || via::connected() == Some(false));
    via::ensure(&no_abort()).unwrap();
    assert_eq!((ssh_starts(), proxy_port(), listens(port)), (2, port, true), "reopened on the same port");
    assert_eq!(logged("ssh", "helper"), [[id.clone(), key.clone()], [id, key]], "with the same key");

    via::turn_off();
    wait_until("turning off to end the relay", Duration::from_secs(5), || !listens(port));
    assert_no_ssh_runs();
}

#[test]
fn switching_encryption_reopens_the_tunnel_on_the_same_port() {
    if !in_child("switching_encryption_reopens_the_tunnel_on_the_same_port") {
        return;
    }
    let (_server, origin) = radio();
    via::turn_on(server_at(HOST)).unwrap();
    let port = proxy_port();
    for (i, encrypt) in [(1, false), (2, true), (3, false), (4, true)] {
        if encrypt {
            script_helper(json!({ "kind": "answers" }));
            via::turn_on(encrypted_at(HOST)).unwrap();
        } else {
            script("tunnel", origin, None);
            via::turn_on(server_at(HOST)).unwrap();
        }
        via::ensure(&no_abort()).unwrap();

        assert_eq!((ssh_starts(), proxy_port(), listens(port)), (i, port, true), "step {i}");
        assert_eq!(last_command(), if encrypt { playr::via_relay::COMMAND } else { "cat" }, "step {i}");
        let start = &logged("ssh", "start")[i - 1];
        assert_eq!(ssh_port(start) == port, !encrypt, "step {i}: {start:?}");
    }
}

#[test]
fn without_encryption_no_key_is_made() {
    if !in_child("without_encryption_no_key_is_made") {
        return;
    }
    let (_server, origin) = radio();
    script("tunnel", origin, None);
    via::turn_on(server_at(HOST)).unwrap();
    via::ensure(&no_abort()).unwrap();
    assert!(!playr::via_relay::key_path().unwrap().exists());
}

/// Opening fails with `why`, and then nothing goes out in any way.
fn assert_fails_closed(what: &str, why: &str) {
    let port = proxy_port();
    assert_eq!(via::ensure(&no_abort()), Err(format!("{VIA}{why}")), "{what}");
    assert_eq!((via::connected(), listens(port)), (Some(false), false), "{what}");
    assert!(via::proxy().is_some() && via::proxy_url().is_some(), "{what}: requests would go out directly");
    assert!(run_ytdlp().is_err_and(|e| e.starts_with(VIA)), "{what}");
    assert_eq!(logged("yt-dlp", "start").len(), 0, "{what}: yt-dlp ran");
    let sent = playr::dash::agent_with(false).get("http://radio.invalid/a").call();
    assert!(sent.is_err(), "{what}");
    assert_eq!(logged("ssh", "connect").len(), 0, "{what}: something was sent through ssh");
    assert!(logged("ssh", "start").iter().all(|a| a.last().unwrap() != "cat"), "{what}: it fell back to a tunnel without encryption");
}

#[test]
fn when_encryption_cannot_start_opening_fails_with_the_reason_and_nothing_is_sent() {
    if !in_child_without_others("when_encryption_cannot_start_opening_fails_with_the_reason_and_nothing_is_sent") {
        return;
    }
    via::turn_on(encrypted_at(HOST)).unwrap();
    let wrong = "the server's helper gave a wrong answer";
    // (what it prints, its errors, whether it stays, the reason)
    let cases = [
        ("", "bash: line 1: python3: command not found\n", false, "the server has no python3, which encrypting needs: install it there, or untick Encrypt"),
        ("", "the server has no OpenSSL library, which the encrypted link needs\n", false, "the server has no OpenSSL library, which the encrypted link needs"),
        ("", "the key arrived damaged\n", false, "the key arrived damaged"),
        ("", "Warning: Permanently added 'x' to the list of known hosts.\nlast words\n", false, "last words"),
        ("playr-relay port none\n", "", true, wrong),
        ("playr-relay port 0\n", "", true, wrong),
    ];
    for (out, err, stays, why) in cases {
        script_helper(json!({ "kind": "says", "out": out, "err": err, "stays": stays }));
        assert_fails_closed(&format!("{out:?} {err:?}"), why);
    }
    script("refuse", 0, None);
    assert_fails_closed("refused", "the server refused the user name or key (a key with a passphrase does not work here)");
}

#[test]
fn a_damaged_key_stops_opening_before_ssh_is_started() {
    if !in_child("a_damaged_key_stops_opening_before_ssh_is_started") {
        return;
    }
    script_helper(json!({ "kind": "answers" }));
    let path = playr::via_relay::key_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "damaged").unwrap();
    via::turn_on(encrypted_at(HOST)).unwrap();

    assert_fails_closed("damaged key", &format!("the key file {} is damaged; delete it and playr makes a new one", path.display()));

    assert_eq!((ssh_starts(), key_on_disk().as_str()), (0, "damaged"));
}

/// As Python words it when the folder there is not writable.
#[test]
fn a_server_that_cannot_keep_the_key_is_not_told_as_a_refused_sign_in() {
    if !in_child("a_server_that_cannot_keep_the_key_is_not_told_as_a_refused_sign_in") {
        return;
    }
    let why = "the server could not keep the key: [Errno 13] Permission denied: '/home/tester/.config/playr'";
    script_helper(json!({ "kind": "says", "err": format!("{why}\n") }));
    via::turn_on(encrypted_at(HOST)).unwrap();
    assert_fails_closed("unwritable", why);
}

#[test]
fn an_ssh_that_ends_without_a_word_is_told_as_without_encryption() {
    if !in_child("an_ssh_that_ends_without_a_word_is_told_as_without_encryption") {
        return;
    }
    script_helper(json!({ "kind": "says" }));
    via::turn_on(encrypted_at(HOST)).unwrap();
    assert_fails_closed("silent", "ssh stopped without saying why");
}

#[test]
fn cancelling_or_turning_off_while_the_helper_starts_is_prompt_and_leaves_no_ssh() {
    if !in_child("cancelling_or_turning_off_while_the_helper_starts_is_prompt_and_leaves_no_ssh") {
        return;
    }
    script("hang", 0, None);
    for (i, how) in ["abort", "thread", "off"].into_iter().enumerate() {
        via::turn_on(encrypted_at(HOST)).unwrap();
        let port = proxy_port();
        let abort = Arc::new(no_abort());
        let given = abort.clone();
        let connecting = std::thread::spawn(move || {
            if how == "thread" {
                via::set_thread_abort(given);
                return via::ensure(&no_abort());
            }
            via::ensure(&given)
        });
        wait_until("ssh to start", STARTS, || ssh_starts() == i + 1);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!connecting.is_finished(), "{how}: it did not wait for the helper");
        assert_eq!(via::connected(), None, "{how}: being opened");

        if how == "off" {
            via::turn_off();
        } else {
            abort.store(true, Ordering::Relaxed);
        }

        let started = Instant::now();
        assert_eq!(connecting.join().unwrap(), Err(format!("{VIA}cancelled")), "{how}");
        assert!(started.elapsed() < AT_ONCE, "{how}: {:?}", started.elapsed());
        wait_until("the tunnel to be settled", GONE,|| via::connected() == Some(false));
        assert!(!listens(port), "{how}");
    }
    assert_no_ssh_runs();
}

#[test]
fn switching_encryption_off_while_the_helper_starts_leaves_no_tunnel() {
    if !in_child("switching_encryption_off_while_the_helper_starts_leaves_no_tunnel") {
        return;
    }
    script_helper(json!({ "kind": "waits" }));
    via::turn_on(encrypted_at(HOST)).unwrap();
    let port = proxy_port();
    let connecting = std::thread::spawn(|| via::ensure(&no_abort()));
    wait_until("the helper to have the key", STARTS, || logged("ssh", "helper").len() == 1);

    via::turn_on(server_at(HOST)).unwrap();
    go();

    assert_eq!(connecting.join().unwrap(), Err(via::SWITCHED.to_string()));
    assert_eq!((via::connected(), listens(port)), (Some(false), false));
    assert_no_ssh_runs();
}

#[test]
fn another_program_on_the_port_is_never_taken_for_the_relay() {
    if !in_child("another_program_on_the_port_is_never_taken_for_the_relay") {
        return;
    }
    script_helper(json!({ "kind": "answers" }));
    via::turn_on(encrypted_at(HOST)).unwrap();
    let taken = proxy_port();
    let foreign = TcpListener::bind((Ipv4Addr::LOCALHOST, taken)).expect("the port is free until the tunnel opens");

    via::ensure(&no_abort()).unwrap();

    assert_ne!(proxy_port(), taken);
    assert_eq!((listens(proxy_port()), ssh_starts()), (true, 1));
    drop(foreign);
}

/// The site is on this computer's own network address, which playr takes for another computer.
#[test]
fn a_file_and_a_stream_play_through_the_real_helper_and_ssh_sees_the_helper_alone() {
    use playr::player::State;
    if !in_child("a_file_and_a_stream_play_through_the_real_helper_and_ssh_sees_the_helper_alone") {
        return;
    }
    let Some(python) = relay_python::find(&test_dir()) else { return };
    let mp3 = fixture_bytes("radio.mp3");
    let routes = vec![
        own_ip::route("/file.mp3", "audio/mpeg", mp3.clone(), true, true),
        own_ip::route("/stream", "audio/mpeg", mp3.clone(), false, false),
    ];
    let Some(site) = own_ip::OwnServer::start(routes) else {
        eprintln!("skipped: this computer has no network address other than loopback");
        return;
    };
    playr::privacy::set_https_only(false);
    script_real_helper(&python, None);
    via::turn_on(encrypted_at(HOST)).unwrap();
    via::ensure(&no_abort()).unwrap();

    let body = playr::dash::agent_with(false).get(site.url("/file.mp3")).call().unwrap().body_mut().read_to_vec().unwrap();
    assert!(body == mp3, "{} of {} bytes", body.len(), mp3.len());
    assert_eq!(play(&site.url("/file.mp3")), (State::Playing, None));
    assert_eq!(play(&site.url("/stream")), (State::Playing, None));
    assert!(run_ytdlp().is_ok());

    let got = site.seen();
    assert!(got.iter().any(|s| matches!(s, own_ip::Seen::Get(p) if p == "/stream")), "{got:?}");
    let connects = logged("ssh", "connect");
    assert!(connects.len() >= 3, "{connects:?}");
    let helper = &connects[0];
    assert!(helper[0].starts_with("[127, 0, 0, 1]:"), "{helper:?}");
    assert!(connects.iter().all(|c| c == helper), "ssh was asked for something else: {connects:?}");
    assert_eq!(ssh_starts(), 1);
    let proxy = format!("socks5h://127.0.0.1:{}", proxy_port());
    assert!(logged("yt-dlp", "start")[0].contains(&proxy), "{:?}", logged("yt-dlp", "start"));
}

// ---------------------------------------------------------------------------------------------
// Streams through the real helper. The site is on this computer, under a name that only the
// server can resolve: whatever reaches it went through ssh.

struct SiteFile {
    path: String,
    content_type: &'static str,
    body: Vec<u8>,
    /// Sent over and over, without an end.
    endless: bool,
    /// Bytes a second; none for at once.
    pace: Option<usize>,
}

fn site_file(path: &str, content_type: &'static str, body: Vec<u8>) -> SiteFile {
    SiteFile { path: path.into(), content_type, body, endless: false, pace: None }
}

#[derive(Default)]
struct Seen {
    paths: std::sync::Mutex<Vec<String>>,
    open: std::sync::atomic::AtomicUsize,
}

struct StreamSite {
    port: u16,
    seen: Arc<Seen>,
}

impl StreamSite {
    fn start(files: Vec<SiteFile>) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (files, seen) = (Arc::new(files), Arc::new(Seen::default()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let (files, log) = (files.clone(), log.clone());
                std::thread::spawn(move || {
                    log.open.fetch_add(1, Ordering::SeqCst);
                    serve_stream(conn, &files, &log);
                    log.open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Self { port, seen }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}:{}{path}", relay_python::SITE, self.port)
    }

    fn gets(&self, path: &str) -> usize {
        self.seen.paths.lock().unwrap().iter().filter(|p| *p == path).count()
    }

    fn open(&self) -> usize {
        self.seen.open.load(Ordering::SeqCst)
    }
}

/// One request. A TLS greeting is hung up on, as by a server without https.
fn serve_stream(mut conn: TcpStream, files: &[SiteFile], seen: &Seen) -> Option<()> {
    conn.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut head = vec![0];
    conn.read_exact(&mut head).ok()?;
    if head[0] == 0x16 {
        return None;
    }
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        conn.read_exact(&mut byte).ok()?;
        head.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&head).to_lowercase();
    let path = String::from_utf8_lossy(&head).split(' ').nth(1)?.to_string();
    seen.paths.lock().unwrap().push(path.clone());
    let Some(file) = files.iter().find(|f| f.path == path) else {
        let _ = conn.write_all(b"HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        return None;
    };
    let len = file.body.len();
    let range = text.lines().find_map(|l| l.strip_prefix("range: bytes=")).and_then(|r| r.split_once('-'));
    let (status, from, to) = match range {
        Some((from, to)) if !file.endless => {
            let from = from.parse::<usize>().ok()?.min(len);
            ("206 Partial Content", from, to.trim().parse::<usize>().map_or(len, |t| (t + 1).min(len)).max(from))
        }
        _ => ("200 OK", 0, len),
    };
    let mut answer = format!("HTTP/1.0 {status}\r\nContent-Type: {}\r\nConnection: close\r\n", file.content_type);
    if !file.endless {
        answer += &format!("Accept-Ranges: bytes\r\nContent-Length: {}\r\n", to - from);
        if status.starts_with("206") {
            answer += &format!("Content-Range: bytes {from}-{}/{len}\r\n", to.max(1) - 1);
        }
    }
    conn.write_all(format!("{answer}\r\n").as_bytes()).ok()?;
    loop {
        match file.pace {
            None => conn.write_all(&file.body[from..to]).ok()?,
            Some(pace) => {
                for piece in file.body[from..to].chunks(pace.div_ceil(20)) {
                    conn.write_all(piece).ok()?;
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        if !file.endless {
            return Some(());
        }
    }
}

/// Via on, encrypted, with the real helper. False, with the reason printed, without Python.
fn real_tunnel() -> bool {
    let Some(python) = relay_python::find(&test_dir()) else { return false };
    playr::privacy::set_https_only(false);
    script_real_helper(&python, None);
    via::turn_on(encrypted_at(HOST)).unwrap();
    true
}

/// Where ssh was asked to connect, each with the number of the ssh it was (from 1).
fn connects_by_ssh() -> Vec<(usize, String)> {
    let mut ssh = 0;
    let mut connects = Vec::new();
    for line in std::fs::read_to_string(bin().join("ssh.log")).unwrap_or_default().lines() {
        let line: Vec<String> = serde_json::from_str(line).expect("a log line");
        match line[0].as_str() {
            "start" => ssh += 1,
            "connect" => connects.push((ssh, line[1].clone())),
            _ => {}
        }
    }
    connects
}

/// That each ssh was only asked for one port of the server itself: the helper's.
fn assert_only_the_helper_was_asked_for() {
    assert!(logged("ssh", "start").iter().all(|a| a.last().unwrap() == playr::via_relay::COMMAND), "a tunnel without encryption");
    let connects = connects_by_ssh();
    assert!(!connects.is_empty());
    for ssh in 1..=ssh_starts() {
        let asked: std::collections::BTreeSet<&String> = connects.iter().filter(|(n, _)| *n == ssh).map(|(_, c)| c).collect();
        assert!(asked.len() <= 1 && asked.iter().all(|c| c.starts_with("[127, 0, 0, 1]:")), "ssh {ssh} was asked for {asked:?}");
    }
}

/// Shows pictures until `done`; the times of those shown.
fn watch(player: &playr::player::Player, what: &str, mut done: impl FnMut(&[f64]) -> bool) -> Vec<f64> {
    let mut shown = Vec::new();
    let started = Instant::now();
    while !done(&shown) {
        assert!(started.elapsed() < Duration::from_secs(60), "timed out waiting for {what}: {shown:?} at {} {:?}", player.shared.position(), player.shared.status());
        if let Some(frame) = player.shared.take_due_frame().0 {
            shown.push(frame.pts);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    shown
}

#[test]
fn a_video_file_and_hls_play_with_picture_and_sound_through_the_real_helper() {
    use playr::player::{Player, State};
    if !in_child("a_video_file_and_hls_play_with_picture_and_sound_through_the_real_helper") || !real_tunnel() {
        return;
    }
    let folder = common::fixture("hls/ts/index.m3u8").parent().unwrap().to_path_buf();
    // Its index is at the front: a direct address is read once, from start to end.
    let mut files = vec![site_file("/film.mp4", "video/mp4", fixture_bytes("h264_faststart_aac.mp4"))];
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let kind = if name.ends_with(".m3u8") { "application/vnd.apple.mpegurl" } else { "video/mp2t" };
        files.push(site_file(&format!("/hls/{name}"), kind, std::fs::read(path).unwrap()));
    }
    let site = StreamSite::start(files);
    for path in ["/film.mp4", "/hls/index.m3u8"] {
        let player = Player::new(Box::new(|| {}));

        assert_eq!(play_in(&player, &site.url(path)), (State::Playing, None), "{path}");

        let status = player.shared.status();
        assert!(status.video.is_some() && status.has_audio, "{path}: {status:?}");
        let shown = watch(&player, "pictures and sound", |shown| shown.len() >= 25 && player.shared.audio.played_secs() >= 1.0);
        assert!(shown.windows(2).all(|w| w[0] < w[1]), "{path}: {shown:?}");
        assert!(shown[0] < 1.0, "{path}: it starts at {}", shown[0]);
        assert!(site.gets(path) >= 1, "{path}");
        player.stop();
    }
    assert!(site.gets("/hls/seg1.ts") >= 1, "{:?}", site.seen.paths.lock().unwrap());
    assert_only_the_helper_was_asked_for();
}

#[test]
fn jumps_land_where_they_should_and_leave_no_connections_behind() {
    use playr::player::{Player, State};
    if !in_child("jumps_land_where_they_should_and_leave_no_connections_behind") || !real_tunnel() {
        return;
    }
    let mut film = site_file("/film.mp4", "video/mp4", fixture_bytes("h264_16s_aac.mp4"));
    // Still being fetched while it plays, so that a jump needs a connection of its own.
    film.pace = Some(60_000);
    let site = StreamSite::start(vec![film]);
    // A web page whose video yt-dlp names: such a file is read in ranges and can be jumped in.
    let page = html_page();
    let answer = json!({ "extractor_key": "TestSite", "title": "A test video", "duration": 16.0,
        "formats": [{ "format_id": "mid", "url": site.url("/film.mp4"), "protocol": "http", "ext": "mp4", "height": 240 }] });
    let mut script: Value = serde_json::from_str(&std::fs::read_to_string(bin().join("fake.json")).unwrap()).unwrap();
    script["answers"] = json!({ page.clone(): answer });
    std::fs::write(bin().join("fake.json"), script.to_string()).unwrap();
    let player = Player::new(Box::new(|| {}));
    assert_eq!(play_in(&player, &page), (State::Playing, None));

    for jumps in [vec![11.0], vec![2.0], vec![5.0, 13.0, 1.0, 12.0, 8.0]] {
        for target in &jumps {
            player.seek(*target);
        }
        let target = *jumps.last().unwrap();
        let shown = watch(&player, "the jump to land", |shown| {
            player.shared.seeking_to().is_none() && shown.len() >= 3 && player.shared.position() >= target + 0.3
        });
        let late: Vec<f64> = shown[shown.len() - 3..].to_vec();
        assert!(late.iter().all(|t| (target - 0.2..target + 4.0).contains(t)), "jumped to {jumps:?}, shown {shown:?}");
        assert!(player.shared.position() < target + 4.0, "jumped to {jumps:?}, at {}", player.shared.position());
        assert_eq!(player.shared.status().state, State::Playing);
        wait_until("the connections of before the jump to close", GONE,|| site.open() <= 2);
    }
    assert!(site.gets("/film.mp4") >= 3, "no jump needed a connection: {}", site.gets("/film.mp4"));

    player.stop();
    wait_until("all connections to close", GONE,|| site.open() == 0);
    assert_only_the_helper_was_asked_for();
}

fn endless_radio() -> StreamSite {
    let mut radio = site_file("/radio", "audio/mpeg", fixture_bytes("radio.mp3"));
    (radio.endless, radio.pace) = (true, Some(32_000));
    StreamSite::start(vec![radio])
}

#[test]
fn a_tunnel_lost_while_playing_is_reopened_or_told_and_never_gone_around() {
    use playr::player::{Player, State};
    if !in_child("a_tunnel_lost_while_playing_is_reopened_or_told_and_never_gone_around") || !real_tunnel() {
        return;
    }
    let site = endless_radio();
    let url = site.url("/radio");
    let player = Player::new(Box::new(|| {}));
    assert_eq!(play_in(&player, &url), (State::Playing, None));
    assert_eq!((site.gets("/radio"), ssh_starts()), (1, 1));
    let notes = player.shared.status().notes;

    kill_fake_ssh();
    wait_until("the fake ssh to end", Duration::from_secs(10), || via::connected() == Some(false));
    let mut status = player.shared.status();
    wait_until("playr to reconnect or to say so", Duration::from_secs(60), || {
        status = player.shared.status();
        status.error.is_some() || status.notes != notes || status.state != State::Playing || site.gets("/radio") > 1
    });
    let told = status.error.is_some() || status.notes != notes;
    assert!(told || site.gets("/radio") > 1, "the loss is told as nothing or as the end: {status:?}");

    assert_eq!(play_again(&player, &url), (State::Playing, None));
    assert_eq!(ssh_starts(), 2, "one new tunnel");
    assert_only_the_helper_was_asked_for();
}

#[test]
fn switching_encryption_while_playing_keeps_each_route_to_itself() {
    use playr::player::{Player, State};
    if !in_child("switching_encryption_while_playing_keeps_each_route_to_itself") || !real_tunnel() {
        return;
    }
    let site = endless_radio();
    let url = site.url("/radio");
    let player = Player::new(Box::new(|| {}));
    assert_eq!(play_in(&player, &url), (State::Playing, None));
    let in_the_clear = format!("{}:{}", relay_python::SITE, site.port);

    // (encrypted, the ssh it opens)
    for (encrypt, ssh) in [(false, 2), (true, 3), (false, 4)] {
        via::turn_on(if encrypt { encrypted_at(HOST) } else { server_at(HOST) }).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(ssh_starts(), ssh - 1, "switching opens nothing by itself");

        // As the window does after a switch.
        assert_eq!(play_again(&player, &url), (State::Playing, None), "ssh {ssh}");

        assert_eq!(ssh_starts(), ssh);
        assert_eq!(last_command(), if encrypt { playr::via_relay::COMMAND } else { "cat" });
        let of = |n: usize| connects_by_ssh().into_iter().filter(|(s, _)| *s == n).map(|(_, c)| c).collect::<Vec<_>>();
        for (n, encrypted) in [(ssh - 1, !encrypt), (ssh, encrypt)] {
            let asked = of(n);
            assert!(!asked.is_empty(), "ssh {n}");
            let clear = asked.iter().filter(|c| **c == in_the_clear).count();
            assert_eq!(clear, if encrypted { 0 } else { asked.len() }, "ssh {n}, encrypted {encrypted}: {asked:?}");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The radio stations without https, with the encrypted-only setting on. ssh takes every address
// to a server on this computer, so a station's own address can be tried without the network.

macro_rules! redirect {
    ($to:literal) => {
        concat!("HTTP/1.0 302 Found\r\nLocation: ", $to, "\r\nContent-Length: 0\r\n\r\n")
    };
}

/// Stations of the catalogue without https, and how [`plain_server`] logs a request to them.
const PLAIN_STATION: &str = "http://stream.radiopik.pl:9004/";
const PLAIN_REQUEST: &str = "stream.radiopik.pl:9004 /";
const PLAIN_HOST: &str = "stream.radiopik.pl";
const OTHER_PLAIN_STATION: &str = "http://213.184.18.156:8000/";
const OTHER_PLAIN_REQUEST: &str = "213.184.18.156:8000 /";

/// Answers the plain requests of `answers` (`host path`) with theirs, and any other with the
/// sound of a radio. Logs every plain request; TLS is hung up on.
fn plain_server(answers: Vec<(&'static str, &'static str)>) -> (u16, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let (log, answers) = (log.clone(), answers.clone());
            std::thread::spawn(move || -> Option<()> {
                conn.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
                let mut head = vec![0];
                conn.read_exact(&mut head).ok()?;
                if head[0] == 0x16 {
                    while bin().join("hold").exists() {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    return None;
                }
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    conn.read_exact(&mut byte).ok()?;
                    head.push(byte[0]);
                }
                let text = String::from_utf8_lossy(&head).to_lowercase();
                let path = text.split(' ').nth(1)?.to_string();
                let host = text.lines().find_map(|l| l.strip_prefix("host: ")).unwrap_or("").trim().to_string();
                let asked = format!("{host} {path}");
                let answer = answers.iter().find(|(a, _)| *a == asked).map(|(_, answer)| *answer);
                log.lock().unwrap().push(asked);
                if let Some(answer) = answer {
                    return conn.write_all(answer.as_bytes()).ok();
                }
                conn.write_all(b"HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\n\r\n").ok()?;
                // Long enough to be seen playing on a busy computer.
                conn.write_all(&fixture_bytes("radio.mp3").repeat(20)).ok()
            });
        }
    });
    (port, seen)
}

fn plain_tunnel_to(port: u16) {
    script("tunnel", port, None);
    assert!(playr::privacy::https_only(), "the setting starts on");
    assert!(playr::radio::is_plain(PLAIN_STATION), "the station these tests use");
    via::turn_on(server_at(HOST)).unwrap();
}

#[test]
fn a_station_without_https_plays_with_the_note_though_encrypted_only_is_on() {
    use playr::player::{Player, State};
    if !in_child("a_station_without_https_plays_with_the_note_though_encrypted_only_is_on") {
        return;
    }
    let (port, seen) = plain_server(vec![]);
    plain_tunnel_to(port);
    let player = Player::new(Box::new(|| {}));

    assert_eq!(play_in(&player, PLAIN_STATION), (State::Playing, None));

    let note = "\u{1f513} unencrypted connection (http): the network can see what is playing";
    assert_eq!(player.shared.status().notes, [note]);
    assert_eq!(*seen.lock().unwrap(), [PLAIN_REQUEST]);
    assert_eq!(logged("ssh", "connect"), [["stream.radiopik.pl:9004"]], "asked for once, unencrypted, at once");
}

#[test]
fn another_address_on_the_same_server_is_refused_under_encrypted_only() {
    use playr::player::State;
    if !in_child("another_address_on_the_same_server_is_refused_under_encrypted_only") {
        return;
    }
    let (port, seen) = plain_server(vec![]);
    plain_tunnel_to(port);
    for rest in [":9004/other", ":9004/?x=1", ":8000/", "/", ":9004//"] {
        let url = format!("http://{PLAIN_HOST}{rest}");
        let (state, error) = play(&url);
        assert_eq!(state, State::Failed, "{url}");
        assert!(error.as_ref().is_some_and(|e| e.starts_with(&refused_start(PLAIN_HOST))), "{url}: {error:?}");
    }
    assert_eq!(*seen.lock().unwrap(), Vec::<String>::new(), "asked unencrypted");
}

#[test]
fn a_station_without_https_that_leads_elsewhere_is_not_followed_there_unencrypted() {
    use playr::player::State;
    if !in_child("a_station_without_https_that_leads_elsewhere_is_not_followed_there_unencrypted") {
        return;
    }
    let mut bad = Vec::new();
    // (what, the station's answer, the host the refusal names)
    let cases = [
        ("another server", redirect!("http://other.invalid/next"), "other.invalid"),
        ("another server in capitals", redirect!("HTTP://OTHER.invalid/next"), "OTHER.invalid"),
        ("another server, for good", "HTTP/1.0 308 Permanent Redirect\r\nLocation: http://other.invalid/next\r\nContent-Length: 0\r\n\r\n", "other.invalid"),
        ("another path", redirect!("http://stream.radiopik.pl:9004/next"), PLAIN_HOST),
        ("a path alone", redirect!("/next"), PLAIN_HOST),
        ("a path without a slash", redirect!("next"), PLAIN_HOST),
        ("a server alone", redirect!("//other.invalid/next"), ""),
        ("itself", redirect!("http://stream.radiopik.pl:9004/"), PLAIN_HOST),
        ("nothing", "HTTP/1.0 302 Found\r\nContent-Length: 0\r\n\r\n", PLAIN_HOST),
        ("a playlist", "HTTP/1.0 200 OK\r\nContent-Type: audio/x-scpls\r\n\r\n[playlist]\nFile1=http://other.invalid/next\n", "other.invalid"),
    ];
    for (what, answer, host) in cases {
        let seen = new_plain_tunnel(vec![(PLAIN_REQUEST, answer)]);

        let (state, error) = play(PLAIN_STATION);

        let seen = seen.lock().unwrap().clone();
        expect!(bad, seen == [PLAIN_REQUEST], "{what}: asked unencrypted for {seen:?}");
        let told = error.as_ref().is_some_and(|e| host.is_empty() || e.starts_with(&refused_start(host)));
        expect!(bad, state == State::Failed && told, "{what}: {state:?} {error:?}");
    }
    finish(bad);
}

/// The start of what is said of `host` when only its unencrypted form could be played.
fn refused_start(host: &str) -> String {
    format!("{host} could not be opened over an encrypted connection (https), and playr is set to encrypted connections only, ")
}

/// A tunnel to a new [`plain_server`]; its log.
fn new_plain_tunnel(answers: Vec<(&'static str, &'static str)>) -> Arc<std::sync::Mutex<Vec<String>>> {
    let (port, seen) = plain_server(answers);
    via::turn_off();
    wait_until("the tunnel to close", GONE, || via::connected() == Some(false));
    script("tunnel", port, None);
    via::turn_on(server_at(HOST)).unwrap();
    seen
}

#[test]
fn a_station_without_https_that_leads_to_https_is_followed_there() {
    if !in_child("a_station_without_https_that_leads_to_https_is_followed_there") {
        return;
    }
    let seen = new_plain_tunnel(vec![(PLAIN_REQUEST, redirect!("https://other.invalid/next"))]);

    // There is no certificate for it here: that it is asked for, encrypted, is what shows.
    let (state, error) = play(PLAIN_STATION);

    assert_eq!(*seen.lock().unwrap(), [PLAIN_REQUEST]);
    assert_eq!(logged("ssh", "connect"), [["stream.radiopik.pl:9004"], ["other.invalid:443"]]);
    assert_eq!(state, playr::player::State::Failed);
    assert!(error.as_ref().is_some_and(|e| e.starts_with("cannot open https://other.invalid/next: ")), "{error:?}");
}

#[test]
fn a_station_without_https_that_leads_to_another_one_plays_that_but_a_loop_ends() {
    use playr::player::State;
    if !in_child("a_station_without_https_that_leads_to_another_one_plays_that_but_a_loop_ends") {
        return;
    }
    let seen = new_plain_tunnel(vec![(PLAIN_REQUEST, redirect!("http://213.184.18.156:8000/"))]);
    assert!(playr::radio::is_plain(OTHER_PLAIN_STATION));
    assert_eq!(play(PLAIN_STATION), (State::Playing, None));
    assert_eq!(*seen.lock().unwrap(), [PLAIN_REQUEST, OTHER_PLAIN_REQUEST]);

    let seen = new_plain_tunnel(vec![
        (PLAIN_REQUEST, redirect!("http://213.184.18.156:8000/")),
        (OTHER_PLAIN_REQUEST, redirect!("http://stream.radiopik.pl:9004/")),
    ]);
    let (state, error) = play(PLAIN_STATION);
    assert!(state == State::Failed && error.is_some(), "{state:?} {error:?}");
    let seen = seen.lock().unwrap().clone();
    assert!((2..=10).contains(&seen.len()), "{seen:?}");
}

#[test]
fn other_ways_to_read_a_station_without_https_do_not_follow_it_elsewhere_either() {
    if !in_child("other_ways_to_read_a_station_without_https_do_not_follow_it_elsewhere_either") {
        return;
    }
    let mut bad = Vec::new();
    type Way = fn() -> Result<(), String>;
    let ways: [(&str, Way); 4] = [
        ("text", || playr::dash::get_text(PLAIN_STATION, &[], 1000).map(drop)),
        ("bytes", || playr::dash::get_bytes(PLAIN_STATION, &[], 1000).map(drop)),
        ("ranges", || playr::dash::HttpFetch::connect(PLAIN_STATION, &[], 100).map(drop)),
        ("HLS", || playr::hls::open(&playr::hls::Location::Url(PLAIN_STATION.into()), None, &[], true, Arc::new(no_abort())).map(drop)),
    ];
    for (what, read) in ways {
        let seen = new_plain_tunnel(vec![(PLAIN_REQUEST, redirect!("http://other.invalid/next"))]);
        let result = read();
        let seen = seen.lock().unwrap().clone();
        expect!(bad, !seen.iter().any(|s| s.starts_with("other.invalid")), "{what}: asked unencrypted for {seen:?}");
        expect!(bad, seen.first().is_some_and(|s| s == PLAIN_REQUEST), "{what}: {seen:?}, {result:?}");
    }
    finish(bad);
}

#[test]
fn with_the_setting_off_redirects_are_followed_as_ever() {
    use playr::player::State;
    if !in_child_without_others("with_the_setting_off_redirects_are_followed_as_ever") {
        return;
    }
    playr::privacy::set_https_only(false);
    let ordinary = "http://ordinary.invalid/";
    let mut bad = Vec::new();
    for (what, url, request, answer, next) in [
        ("a station without https", PLAIN_STATION, PLAIN_REQUEST, redirect!("http://other.invalid/next"), "other.invalid /next"),
        ("its path alone", PLAIN_STATION, PLAIN_REQUEST, redirect!("/next"), "stream.radiopik.pl:9004 /next"),
        ("an ordinary address", ordinary, "ordinary.invalid /", redirect!("http://other.invalid/next"), "other.invalid /next"),
        ("its path alone, ordinary", ordinary, "ordinary.invalid /", redirect!("/next"), "ordinary.invalid /next"),
    ] {
        let seen = new_plain_tunnel(vec![(request, answer)]);
        let played = play(url);
        expect!(bad, played == (State::Playing, None), "{what}: {played:?}");
        expect!(bad, *seen.lock().unwrap() == [request, next], "{what}: {:?}", seen.lock().unwrap());
    }
    for (what, url, request, answer) in [
        ("a station without https", PLAIN_STATION, PLAIN_REQUEST, redirect!("http://stream.radiopik.pl:9004/")),
        ("an ordinary address", ordinary, "ordinary.invalid /", redirect!("http://ordinary.invalid/")),
    ] {
        let seen = new_plain_tunnel(vec![(request, answer)]);
        let (state, error) = play(url);
        expect!(bad, state == State::Failed && error.is_some(), "{what}, to itself: {state:?} {error:?}");
        let asked = seen.lock().unwrap().len();
        expect!(bad, (2..=20).contains(&asked), "{what}, to itself: {asked} requests");
    }
    finish(bad);
}

// ---------------------------------------------------------------------------------------------
// The window, in headless frames.

struct Window {
    ctx: eframe::egui::Context,
    via: playr::ui_via::ViaWindow,
    time: f64,
    texts: Vec<(String, eframe::egui::Rect)>,
}

impl Window {
    fn new() -> Self {
        let mut window = Self { ctx: Default::default(), via: Default::default(), time: 0.0, texts: Vec::new() };
        window.frame(vec![]);
        window
    }

    fn frame(&mut self, events: Vec<eframe::egui::Event>) {
        use eframe::egui::{self, Shape};
        fn texts(shape: &Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                Shape::Vec(shapes) => shapes.iter().for_each(|s| texts(s, out)),
                Shape::Text(t) => out.push((t.galley.text().to_string(), t.visual_bounding_rect())),
                _ => {}
            }
        }
        self.time += 0.1;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 700.0));
        let input = egui::RawInput { screen_rect: Some(screen), time: Some(self.time), events, ..Default::default() };
        let via = &mut self.via;
        let mut out = self.ctx.clone().run_ui(input, |ui| {
            via.row(ui);
            via.show(&ui.ctx().clone());
        });
        out.textures_delta.clear();
        self.texts.clear();
        out.shapes.iter().for_each(|s| texts(&s.shape, &mut self.texts));
    }

    fn place(&self, text: &str) -> eframe::egui::Rect {
        self.texts.iter().find(|(t, _)| t == text).unwrap_or_else(|| panic!("no {text:?} in {:?}", self.texts)).1
    }

    fn click_at(&mut self, pos: eframe::egui::Pos2) {
        use eframe::egui::{Event, Modifiers, PointerButton};
        // A new window is laid out over a few frames.
        self.frame(vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            self.frame(vec![Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }]);
        }
        for _ in 0..4 {
            self.frame(vec![]);
        }
    }

    fn click(&mut self, text: &str) {
        self.click_at(self.place(text).center());
    }

    /// Types into the field beside this label.
    fn type_into(&mut self, label: &str, text: &str) {
        let column = self.place("Encrypt links with AES-256").left();
        self.click_at(eframe::egui::pos2(column + 20.0, self.place(label).center().y));
        self.frame(vec![eframe::egui::Event::Text(text.into())]);
    }

    fn shows(&self, text: &str) -> bool {
        self.texts.iter().any(|(t, _)| t == text)
    }

    fn accept(&mut self) {
        self.click("OK");
        assert!(!self.shows("OK"), "the window stayed open: {:?}", self.texts);
        wait_until("the opening to end", Duration::from_secs(10), || via::connected().is_some() && ssh_starts() > 0);
    }
}

fn accepted_and_saved() -> (Option<bool>, Option<bool>) {
    (via::server().map(|s| s.encrypt), via::load(&via::settings_path().unwrap()).map(|s| s.encrypt))
}

#[test]
fn the_window_starts_with_encryption_on_and_remembers_what_was_chosen() {
    if !in_child("the_window_starts_with_encryption_on_and_remembers_what_was_chosen") {
        return;
    }
    script("refuse", 0, None);
    let key = key_file(&test_dir());

    let mut window = Window::new();
    window.click("Via server");
    for (label, text) in [("Host or IP", HOST), ("User name", "tester"), ("Private key file", &key)] {
        window.type_into(label, text);
    }
    window.accept();
    let server = via::server().unwrap();
    assert_eq!((server.host.as_str(), server.user.as_str(), server.port, server.key.as_str()), (HOST, "tester", 22, key.as_str()));
    assert_eq!(accepted_and_saved(), (Some(true), Some(true)), "at first");

    // (a playr started anew, clicks on the tick, what it then is)
    for (i, (anew, clicks, expected)) in [(false, 1, false), (true, 0, false), (true, 1, true), (false, 0, true), (true, 2, true)].into_iter().enumerate() {
        via::turn_off();
        if anew {
            window = Window::new();
        }
        window.frame(vec![]);
        window.click("Via server");
        for _ in 0..clicks {
            window.click("Encrypt links with AES-256");
        }
        window.accept();
        assert_eq!(accepted_and_saved(), (Some(expected), Some(expected)), "step {i}");
    }
}

#[test]
fn settings_saved_before_encryption_existed_open_with_it_on() {
    if !in_child("settings_saved_before_encryption_existed_open_with_it_on") {
        return;
    }
    script("refuse", 0, None);
    let path = via::settings_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, json!({ "host": HOST, "port": 2222, "user": "tester", "key": key_file(&test_dir()) }).to_string()).unwrap();

    let mut window = Window::new();
    window.click("Via server");
    window.accept();

    assert_eq!(via::server(), Some(encrypted_at(HOST)));
    assert_eq!(accepted_and_saved(), (Some(true), Some(true)));
}

#[test]
fn the_row_says_whether_the_connection_is_encrypted() {
    if !in_child("the_row_says_whether_the_connection_is_encrypted") {
        return;
    }
    let (_server, origin) = radio();
    for (encrypt, expected) in [(true, "connected, encrypted"), (false, "connected")] {
        if encrypt {
            script_helper(json!({ "kind": "answers" }));
        } else {
            script("tunnel", origin, None);
        }
        let path = via::settings_path().unwrap();
        via::save(&path, &if encrypt { encrypted_at(HOST) } else { server_at(HOST) }).unwrap();
        via::turn_off();
        let mut window = Window::new();
        window.frame(vec![]);
        // The server of before would be shown rather than the saved one.
        if !encrypt {
            via::turn_on(server_at(HOST)).unwrap();
            via::turn_off();
        }
        window.click("Via server");
        window.accept();
        wait_until("the row to say it", Duration::from_secs(10), || {
            window.frame(vec![]);
            window.shows(expected)
        });
    }
}

// ---------------------------------------------------------------------------------------------
// The route, and what was asked for on another one.

#[test]
fn the_route_is_empty_when_off_and_the_servers_label_when_on() {
    if !in_child("the_route_is_empty_when_off_and_the_servers_label_when_on") {
        return;
    }
    assert_eq!(via::route(), "");
    via::turn_on(server_at(HOST)).unwrap();
    assert_eq!(via::route(), "tester@server.invalid:2222");
    via::turn_on(server_at("other.invalid")).unwrap();
    assert_eq!(via::route(), "tester@other.invalid:2222");
    via::turn_off();
    assert_eq!(via::route(), "");
}

/// A server of files and of one web page, all on this computer.
fn media_server() -> common::range_http::RangeServer {
    use common::range_http::{Mode, RangeServer};
    let tracks: Vec<Value> =
        ["One", "Two"].iter().map(|n| json!({ "title": format!("Title {n}"), "subtitle": format!("Artist {n}"), "duration": 12_000 })).collect();
    let data = json!({ "props": { "pageProps": { "state": { "data": { "entity": { "name": "Two Songs", "trackList": tracks } } } } } });
    let embed = format!("<html><body><script id=\"__NEXT_DATA__\" type=\"application/json\">{data}</script></body></html>");
    RangeServer::start(vec![
        ("/a.m4a", Mode::Ranged, fixture_bytes("dash_audio.m4a")),
        ("/v.mp4", Mode::Ranged, fixture_bytes("h264_aac.mp4")),
        ("/embed/playlist/2PdmdWWClhyLiIkK1fZeuV", Mode::IgnoresRange, embed.into_bytes()),
    ])
}

/// A web page on this computer, for every path.
fn html_page() -> String {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let url = format!("http://{}/watch/1", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).is_ok_and(|n| n == 1) {
                    head.push(byte[0]);
                }
                let body = "<html><body><video></video></body></html>";
                let _ = write!(conn, "HTTP/1.0 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            });
        }
    });
    url
}

fn youtube_answer(id: &str, sound: &str) -> Value {
    json!({
        "id": id, "title": format!("Video {id}"), "duration": 12.0,
        "formats": [{ "format_id": "140", "url": sound, "vcodec": "none", "acodec": "mp4a.40.2",
                      "protocol": "https", "ext": "m4a", "language": "en", "abr": 96.0 }],
    })
}

/// The two kinds of lookups the player keeps: (what, address, yt-dlp's answer).
fn lookups(media: &common::range_http::RangeServer) -> Vec<(&'static str, String, Value)> {
    let youtube = "https://www.youtube.com/watch?v=aB3_-x9Zq0Y".to_string();
    let page = html_page();
    let page_answer = json!({ "extractor_key": "TestSite", "title": "A test video", "duration": 2.0,
        "formats": [{ "format_id": "mid", "url": media.url("/v.mp4"), "protocol": "http", "ext": "mp4", "height": 240 }] });
    vec![("YouTube", youtube, youtube_answer("aB3_-x9Zq0Y", &media.url("/a.m4a"))), ("page", page, page_answer)]
}

fn runs_for(address: &str) -> usize {
    logged("yt-dlp", "start").iter().filter(|a| a.last().is_some_and(|l| l == address)).count()
}

#[test]
fn a_lookup_is_used_again_on_its_route_and_not_on_another() {
    use playr::player::{Player, State};
    if !in_child("a_lookup_is_used_again_on_its_route_and_not_on_another") {
        return;
    }
    let media = media_server();
    for (what, address, answer) in lookups(&media) {
        script_answers(&json!({ address.clone(): answer }), false);
        let player = Player::new(Box::new(|| {}));
        // (server, yt-dlp runs after opening there)
        let steps = [(None, 1), (None, 1), (Some(HOST), 2), (Some(HOST), 2), (Some("other.invalid"), 3), (None, 4)];
        for (i, (server, runs)) in steps.into_iter().enumerate() {
            match server {
                Some(host) => via::turn_on(server_at(host)).unwrap(),
                None => via::turn_off(),
            }
            assert_eq!(play_again(&player, &address), (State::Playing, None), "{what}, step {i}");
            assert_eq!(runs_for(&address), runs, "{what}, step {i}");
        }
    }
}

/// [`play_in`] after a stop, so that an earlier playback of the same address is not taken for it.
fn play_again(player: &playr::player::Player, target: &str) -> (playr::player::State, Option<String>) {
    player.stop();
    wait_until("idle", Duration::from_secs(10), || player.shared.status().state == playr::player::State::Idle);
    play_in(player, target)
}

#[test]
fn a_switch_during_a_lookup_says_so_and_keeps_nothing() {
    use playr::player::{Player, State};
    if !in_child("a_switch_during_a_lookup_says_so_and_keeps_nothing") {
        return;
    }
    let media = media_server();
    for (what, address, answer) in lookups(&media) {
        let _ = std::fs::remove_file(bin().join("go"));
        script_answers(&json!({ address.clone(): answer }), true);
        let player = Player::new(Box::new(|| {}));
        player.shared.audio.set_volume(0.0);
        player.open(address.clone());
        wait_until(&format!("{what}: yt-dlp to run"), Duration::from_secs(20), || runs_for(&address) == 1);

        via::turn_on(server_at(HOST)).unwrap();
        go();

        let mut status = player.shared.status();
        wait_until(&format!("{what}: the lookup to end"), Duration::from_secs(20), || {
            status = player.shared.status();
            !matches!(status.state, State::Idle | State::Loading)
        });
        assert_eq!((status.state, status.error.as_deref()), (State::Failed, Some(via::SWITCHED)), "{what}");
        assert_eq!(runs_for(&address), 1, "{what}");
        // Back on the first route, the answer from before the switch is not there.
        via::turn_off();
        assert_eq!(play_again(&player, &address), (State::Playing, None), "{what}");
        assert_eq!(runs_for(&address), 2, "{what}: the answer from before the switch was kept");
    }
}

#[test]
fn a_next_entry_looked_up_on_another_route_is_looked_up_again() {
    use playr::player::{Player, State};
    if !in_child("a_next_entry_looked_up_on_another_route_is_looked_up_again") {
        return;
    }
    let media = media_server();
    // The child runs this one test; no other thread reads the environment yet.
    unsafe { std::env::set_var(playr::spotify::EMBED_ENV, media.url("/embed")) };
    let watch = |id: &str| format!("https://www.youtube.com/watch?v={id}");
    let sound = media.url("/a.m4a");
    let answers = json!({
        "ytsearch5:Artist One Title One": { "entries": [{ "id": "AAAAAAAAAA1", "duration": 12.0 }] },
        "ytsearch5:Artist Two Title Two": { "entries": [{ "id": "DDDDDDDDDD4", "duration": 12.0 }] },
        watch("AAAAAAAAAA1"): youtube_answer("AAAAAAAAAA1", &sound),
        watch("DDDDDDDDDD4"): youtube_answer("DDDDDDDDDD4", &sound),
    });
    script_answers(&answers, false);
    let list = "https://open.spotify.com/playlist/2PdmdWWClhyLiIkK1fZeuV";
    let player = Player::new(Box::new(|| {}));
    player.shared.audio.set_volume(0.0);
    player.set_speed(2.0);
    player.open(list);
    wait_until("the next entry to be looked up", Duration::from_secs(20), || runs_for(&watch("DDDDDDDDDD4")) == 1);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(player.shared.status().entry, 0, "entry 1 still plays");

    via::turn_on(server_at(HOST)).unwrap();

    wait_until("entry 2 to play", Duration::from_secs(30), || {
        let status = player.shared.status();
        status.entry == 1 && status.state == State::Playing
    });
    assert_eq!(runs_for(&watch("DDDDDDDDDD4")), 2, "the lookup from the other route was used");
}

// ---------------------------------------------------------------------------------------------
// yt-dlp.

fn run_ytdlp() -> Result<String, String> {
    playr::youtube::run_quiet(&bin().join(exe_name("yt-dlp")), &["-J", "--", "https://video.invalid/v"], Duration::from_secs(20), &no_abort())
}

#[test]
fn ytdlp_gets_the_proxy_while_via_is_on_and_nothing_while_it_is_off() {
    if !in_child("ytdlp_gets_the_proxy_while_via_is_on_and_nothing_while_it_is_off") {
        return;
    }
    let (_server, origin) = radio();
    script("tunnel", origin, None);
    let direct = vec!["--compat-options", "no-certifi", "-J", "--", "https://video.invalid/v"];
    assert_eq!(run_ytdlp().map(|s| s.trim().to_string()), Ok("answer".to_string()));
    assert_eq!((logged("yt-dlp", "start"), ssh_starts()), (vec![direct.iter().map(|s| s.to_string()).collect::<Vec<_>>()], 0));

    via::turn_on(server_at(HOST)).unwrap();
    assert!(run_ytdlp().is_ok());

    let url = format!("socks5h://127.0.0.1:{}", proxy_port());
    let expected = ["--compat-options", "no-certifi", "--ignore-config", "--proxy", &url, "-J", "--", "https://video.invalid/v"];
    assert_eq!(logged("yt-dlp", "start")[1], expected);
    assert_eq!(ssh_starts(), 1, "the tunnel is opened first");

    via::turn_off();
    assert!(run_ytdlp().is_ok());
    assert_eq!(logged("yt-dlp", "start")[2], direct);
}

/// yt-dlp run with these arguments: what came of it, the arguments it got, what it was asked as
/// if by arguments alone.
fn ran(args: &[&str]) -> (Result<String, String>, Vec<String>, Vec<String>) {
    let before = logged("yt-dlp", "arguments").len();
    let result = playr::youtube::run_quiet(&bin().join(exe_name("yt-dlp")), args, Duration::from_secs(40), &no_abort());
    let last = |kind| logged("yt-dlp", kind).get(before).cloned().expect("yt-dlp ran");
    (result.map(|s| s.trim().to_string()), last("arguments"), last("start"))
}

fn page_of(heights: &[Option<u32>]) -> playr::sites::Page {
    use playr::sites::{Format, Page};
    let formats = heights
        .iter()
        .map(|h| Format {
            id: h.map_or("unknown".to_string(), |h| format!("{h}p")),
            url: "https://cdn.invalid/v.mp4".into(),
            ext: None,
            width: None,
            height: *h,
            tbr: None,
            hls: false,
            audio: None,
        })
        .collect();
    Page { site: "S".into(), title: "T".into(), duration: None, headers: vec![], formats, only_unplayable: false }
}

#[test]
fn a_page_starts_at_720_at_most_while_via_is_on_and_at_1080_while_it_is_off() {
    if !in_child("a_page_starts_at_720_at_most_while_via_is_on_and_at_1080_while_it_is_off") {
        return;
    }
    let some = |heights: &[u32]| heights.iter().copied().map(Some).collect::<Vec<_>>();
    // (the heights, the default with via off and on)
    let cases = [
        (some(&[240, 360, 480, 720, 1080, 1440]), Some("1080p"), Some("720p")),
        (some(&[480, 719, 721, 1081]), Some("721p"), Some("719p")),
        (some(&[480, 720]), Some("720p"), Some("720p")),
        (some(&[480]), Some("480p"), Some("480p")),
        (some(&[480, 1080]), Some("1080p"), Some("480p")),
        (some(&[1080, 1440]), Some("1080p"), Some("1080p")),
        (some(&[1440, 2160]), Some("1440p"), Some("1440p")),
        (vec![Some(480), None, Some(2160)], Some("unknown"), Some("unknown")),
        (vec![None, Some(480), Some(1080)], Some("1080p"), Some("480p")),
        (vec![None], Some("unknown"), Some("unknown")),
        (vec![], None, None),
    ];
    let mut bad = Vec::new();
    for on in [false, true, false, true] {
        set_via(on);
        for (heights, off_default, on_default) in &cases {
            let page = page_of(heights);
            let expected = if on { *on_default } else { *off_default };
            let default = page.default_format().map(|f| f.id.as_str());
            expect!(bad, default == expected, "on {on}, {heights:?}: {default:?}, expected {expected:?}");
            for id in [None, Some("gone")] {
                let picked = page.pick(id).map(|f| f.id.as_str());
                expect!(bad, picked == expected, "on {on}, {heights:?}, {id:?} chosen: {picked:?}");
            }
            for format in &page.formats {
                let picked = page.pick(Some(&format.id)).map(|f| f.id.as_str());
                expect!(bad, picked == Some(format.id.as_str()), "on {on}, {} chosen: {picked:?}", format.id);
            }
        }
    }
    finish(bad);
}

#[test]
fn the_best_of_the_sites_playlist_up_to_720_is_the_default_while_via_is_on() {
    if !in_child("the_best_of_the_sites_playlist_up_to_720_is_the_default_while_via_is_on") {
        return;
    }
    let playlist = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=3,RESOLUTION=1920x1080\n1080.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2,RESOLUTION=1280x720\n720.m3u8\n";
    let mut page = page_of(&[Some(240), Some(360)]);
    playr::sites::add_hls(&mut page.formats, playlist, "https://hls.invalid/l.m3u8");
    let all: Vec<&str> = page.formats.iter().map(|f| f.id.as_str()).collect();
    assert_eq!(all, ["240p", "360p", "720p", "1080p"]);
    for (on, expected) in [(false, "1080p"), (true, "720p")] {
        set_via(on);
        assert_eq!(page.default_format().map(|f| f.id.as_str()), Some(expected), "on {on}");
        assert_eq!(page.pick(Some("1080p")).map(|f| f.id.as_str()), Some("1080p"), "on {on}");
    }
}

#[test]
fn youtube_starts_at_the_same_quality_whether_via_is_on_or_off() {
    if !in_child("youtube_starts_at_the_same_quality_whether_via_is_on_or_off") {
        return;
    }
    let video = |id: &str, height: u32| {
        json!({ "format_id": id, "url": "https://cdn.invalid/v", "vcodec": "avc1.640028", "acodec": "none", "protocol": "https",
                "ext": "mp4", "width": height * 16 / 9, "height": height, "fps": 25, "tbr": height })
    };
    let answer = json!({ "id": "aB3_-x9Zq0Y", "title": "T", "duration": 12.0, "formats": [video("136", 720), video("137", 1080)] });
    let parsed = playr::youtube::parse_info(&answer.to_string()).expect("an answer");
    for on in [false, true] {
        set_via(on);
        assert_eq!(parsed.default_video().map(|f| f.id.as_str()), Some("137"), "on {on}");
    }
}

#[test]
fn the_target_comes_over_the_standard_input_and_not_in_the_arguments() {
    if !in_child("the_target_comes_over_the_standard_input_and_not_in_the_arguments") {
        return;
    }
    let (_server, origin) = radio();
    script("tunnel", origin, None);
    let base = ["--compat-options", "no-certifi"];
    let mut bad = Vec::new();
    // (the target, what comes over the standard input, none when it stays in the arguments)
    let cases = [
        ("https://video.invalid/v?a=1&b=2", Some("https://video.invalid/v?a=1&b=2")),
        ("https://video.invalid/żółw?q=ą", Some("https://video.invalid/%C5%BC%C3%B3%C5%82w?q=%C4%85")),
        ("ytsearch5:one two", Some("ytsearch5:one two")),
        ("ytsearch5:Björk Jóga", None),
        ("ytsearch5:one #two", None),
        ("https://żółw.invalid/v", None),
        ("https://video.invalid/v\nhttps://other.invalid/w", None),
    ];
    for (target, sent) in cases {
        let (result, arguments, asked) = ran(&["-J", "--no-warnings", "--", target]);
        let mut expected: Vec<&str> = base.into_iter().chain(["-J", "--no-warnings"]).collect();
        expected.extend(if sent.is_some() { ["--batch-file", "-"] } else { ["--", target] });
        expect!(bad, result == Ok("answer".into()), "{target:?}: {result:?}");
        expect!(bad, arguments == expected, "{target:?}: {arguments:?}, expected {expected:?}");
        expect!(bad, asked.last().map(String::as_str) == Some(sent.unwrap_or(target)), "{target:?}: asked {asked:?}");
    }
    via::turn_on(server_at(HOST)).unwrap();
    let (result, arguments, asked) = ran(&["-J", "--", "https://video.invalid/v"]);
    let url = format!("socks5h://127.0.0.1:{}", proxy_port());
    let via = ["--compat-options", "no-certifi", "--ignore-config", "--proxy", &url, "-J", "--batch-file", "-"];
    expect!(bad, result == Ok("answer".into()) && arguments == via, "via on: {result:?} {arguments:?}");
    expect!(bad, asked.last().is_some_and(|l| l == "https://video.invalid/v"), "via on: {asked:?}");
    finish(bad);
}

#[test]
fn a_command_without_a_target_gets_no_input_and_its_arguments_unchanged() {
    if !in_child("a_command_without_a_target_gets_no_input_and_its_arguments_unchanged") {
        return;
    }
    script("refuse", 0, None);
    for args in [&["-U"][..], &["-J", "https://video.invalid/v"], &["--"], &["--", "a", "b"], &["-J", "--", "ytsearch5:Björk"]] {
        let (result, arguments, _) = ran(args);
        let expected: Vec<&str> = ["--compat-options", "no-certifi"].into_iter().chain(args.iter().copied()).collect();
        assert_eq!((result, arguments), (Ok("answer".to_string()), expected.iter().map(|s| s.to_string()).collect()), "{args:?}");
        assert_eq!(logged("yt-dlp", "input").last(), Some(&vec![String::new()]), "{args:?}");
    }
}

#[test]
fn a_ytdlp_that_never_reads_its_input_can_be_cancelled_at_once() {
    if !in_child("a_ytdlp_that_never_reads_its_input_can_be_cancelled_at_once") {
        return;
    }
    std::fs::write(bin().join("fake.json"), json!({ "reads": false }).to_string()).unwrap();
    // More than the pipe holds.
    let long = format!("https://video.invalid/{}", "x".repeat(1 << 20));
    let abort = Arc::new(no_abort());
    let set = abort.clone();
    let setter = std::thread::spawn(move || {
        wait_until("yt-dlp to run", STARTS, || logged("yt-dlp", "arguments").len() == 1);
        std::thread::sleep(Duration::from_millis(300));
        set.store(true, Ordering::Relaxed);
        Instant::now()
    });

    let result = playr::youtube::run_quiet(&bin().join(exe_name("yt-dlp")), &["-J", "--", &long], Duration::from_secs(50), &abort);

    let took = setter.join().unwrap().elapsed();
    assert_eq!(result, Err("cancelled".to_string()));
    assert!(took < AT_ONCE, "cancelling took {took:?}");
    if cfg!(windows) {
        wait_until("yt-dlp to be gone", GONE, || std::fs::remove_file(bin().join(exe_name("yt-dlp"))).is_ok());
    }
}

#[test]
fn an_error_of_ytdlp_is_told_as_before_without_what_it_says_of_its_input() {
    if !in_child("an_error_of_ytdlp_is_told_as_before_without_what_it_says_of_its_input") {
        return;
    }
    let mut bad = Vec::new();
    for (error, expected) in [
        ("ERROR: [generic] Unsupported URL: x", Some("[generic] Unsupported URL: x")),
        ("ERROR: first\nERROR: second", Some("second")),
        ("ERROR: the one\nafter it", Some("the one")),
        ("yt-dlp: error: no such option: -Q", Some("yt-dlp: error: no such option: -Q")),
        ("a reason\n\n", Some("a reason")),
        ("", None),
        ("a reason\nReading URLs from STDIN - EOF (Ctrl+Z) to end", Some("a reason")),
    ] {
        script("refuse", 0, Some(error));
        let mut told = Vec::new();
        // Over the standard input, and as before.
        for args in [["-J", "--", "https://video.invalid/v"], ["-J", "--", "https://żółw.invalid/v"]] {
            let (result, ..) = ran(&args);
            let told_here = result.expect_err("it failed");
            expect!(bad, !told_here.contains("Reading URLs"), "{error:?}, {args:?}: {told_here}");
            match expected {
                Some(expected) => expect!(bad, told_here == expected, "{error:?}, {args:?}: {told_here:?}"),
                // The system's own words for the exit code are in brackets.
                None => expect!(bad, told_here.starts_with("yt-dlp failed (") && told_here.ends_with(')'), "{error:?}, {args:?}: {told_here:?}"),
            }
            told.push(told_here);
        }
        expect!(bad, told[0] == told[1], "{error:?}: {told:?}");
    }
    finish(bad);
}

#[test]
fn no_program_the_player_starts_has_the_link_in_its_arguments() {
    use playr::player::{Player, State};
    if !in_child("no_program_the_player_starts_has_the_link_in_its_arguments") {
        return;
    }
    let media = media_server();
    let looked_up = lookups(&media);
    for on in [false, true] {
        for (what, address, answer) in &looked_up {
            script_answers(&json!({ address.clone(): answer }), false);
            set_via(on);
            let before = runs_for(address);
            let player = Player::new(Box::new(|| {}));
            assert_eq!(play_in(&player, address), (State::Playing, None), "{what}, on {on}");
            assert_eq!(runs_for(address), before + 1, "{what}, on {on}: yt-dlp was asked");
            player.stop();
        }
    }
    assert!(logged("ssh", "arguments").len() == 1 && logged("yt-dlp", "arguments").len() == 2 * looked_up.len());
    for (what, address, _) in &looked_up {
        let rest = address.split_once("://").unwrap().1;
        for program in ["ssh", "yt-dlp"] {
            for arguments in logged(program, "arguments") {
                assert!(!arguments.iter().any(|a| a.contains(rest) || a.contains("aB3_-x9Zq0Y")), "{what}: {program} {arguments:?}");
            }
        }
    }
}

#[test]
fn ytdlp_does_not_run_without_the_tunnel() {
    if !in_child("ytdlp_does_not_run_without_the_tunnel") {
        return;
    }
    script("refuse", 0, None);
    via::turn_on(server_at(HOST)).unwrap();

    let result = run_ytdlp();

    assert!(result.as_ref().is_err_and(|e| e.starts_with(VIA)), "{result:?}");
    assert_eq!(logged("yt-dlp", "start"), Vec::<Vec<String>>::new());
}

#[test]
fn youtube_taking_the_server_for_a_bot_is_told_as_that() {
    if !in_child("youtube_taking_the_server_for_a_bot_is_told_as_that") {
        return;
    }
    let (_server, origin) = radio();
    let bot = "ERROR: [youtube] abc: Sign in to confirm you're not a bot. Use --cookies";
    script("tunnel", origin, Some(bot));
    assert_eq!(run_ytdlp(), Err("[youtube] abc: Sign in to confirm you're not a bot. Use --cookies".to_string()), "off");

    via::turn_on(server_at(HOST)).unwrap();
    let refused = run_ytdlp();
    script("tunnel", origin, Some("ERROR: [youtube] abc: Video unavailable"));
    let other = run_ytdlp();

    assert_eq!(refused, Err(BOT_WITHOUT_COOKIES.to_string()));
    assert_eq!(other, Err("[youtube] abc: Video unavailable".to_string()));
}

const BOT_WITHOUT_COOKIES: &str = "YouTube refuses your server: it asks it to sign in, to prove it is not a bot. Set a cookies file in the Via server window, or untick Via server";
const BOT_WITH_COOKIES: &str = "YouTube refuses your server: the cookies file in the Via server window no longer works there. Export a fresh one from your browser, or untick Via server";

#[test]
fn a_cookies_file_that_cannot_be_used_is_told_as_that_once_youtube_refuses() {
    if !in_child("a_cookies_file_that_cannot_be_used_is_told_as_that_once_youtube_refuses") {
        return;
    }
    let (_server, origin) = radio();
    let dir = test_dir();
    let bot = "ERROR: [youtube] abc: Sign in to confirm you're not a bot. Use --cookies";
    let gone = dir.join("gone.txt");
    let other = PathBuf::from(cookie_file(&dir.join("other.txt"), &cookie_line("bank.invalid", "n", "synthetic")));
    let good = PathBuf::from(cookie_file(&dir.join("good.txt"), &cookie_line("youtube.com", "n", "synthetic")));
    // A folder where playr's copy of the cookies is to be written.
    let blocker = playr::cookies::ytdlp_via_copy_path().expect("a data folder");
    via::turn_on(server_at(HOST)).unwrap();
    let mut bad = Vec::new();
    let unusable = |why: &str| {
        format!("YouTube refuses your server: it asks it to sign in, and the cookies file in the Via server window cannot be used ({why}). Choose another there, or untick Via server")
    };
    let unreadable = unusable(&format!("cannot read {}: \u{0}", gone.display()));
    let (before_os, after_os) = unreadable.split_once('\u{0}').unwrap();
    // (the file, whether its copy cannot be written, what yt-dlp says, what the user must be
    // told: the whole of it, or around what the system says)
    let cases = [
        (None, false, bot, BOT_WITHOUT_COOKIES.to_string()),
        (Some(&gone), false, bot, unreadable.clone()),
        (Some(&other), false, bot, unusable(&format!("{} has no YouTube or Google cookies", other.display()))),
        (Some(&good), false, bot, BOT_WITH_COOKIES.to_string()),
        (Some(&good), true, bot, unusable("playr cannot write its copy of it")),
        (Some(&gone), false, "ERROR: [youtube] abc: Video unavailable", "[youtube] abc: Video unavailable".to_string()),
    ];
    for (i, (file, blocked, says, told)) in cases.into_iter().enumerate() {
        script("tunnel", origin, Some(says));
        via::set_cookies(file.cloned());
        if blocked {
            // The copy written for an earlier case.
            let _ = std::fs::remove_file(&blocker);
            std::fs::create_dir_all(&blocker).unwrap();
        } else if blocker.is_dir() {
            std::fs::remove_dir(&blocker).unwrap();
        }
        let (_, error) = play(&format!("https://www.youtube.com/watch?v=aB3_-x9Zq{i}Y"));
        let error = error.unwrap_or_default();
        if told == unreadable {
            let os = error.strip_prefix(before_os).and_then(|e| e.strip_suffix(after_os));
            expect!(bad, os.is_some_and(|os| !os.is_empty()), "case {i}: {error}");
        } else {
            expect!(bad, error == told, "case {i}: {error:?}, expected {told:?}");
        }
    }
    finish(bad);
}

fn script_error_bytes(origin: u16, error: &[u8]) {
    std::fs::write(bin().join("fake.json"), json!({ "ssh": "tunnel", "origin": origin, "error bytes": error }).to_string()).unwrap();
}

#[test]
fn cookies_that_no_longer_work_on_the_server_are_told_as_that() {
    use playr::cookies::{parse, ytdlp_via_copy};
    if !in_child("cookies_that_no_longer_work_on_the_server_are_told_as_that") {
        return;
    }
    let (_server, origin) = radio();
    let bot = "ERROR: [youtube] abc: Sign in to confirm you're not a bot. Use --cookies";
    script("tunnel", origin, Some(bot));
    let own = ytdlp_via_copy(&parse(&cookie_line("youtube.com", "n1", "synthetic-1")).unwrap()).unwrap();
    via::turn_on(server_at(HOST)).unwrap();
    let url = "https://www.youtube.com/watch?v=aB3_-x9Zq0Y";
    let resolved = |cookies| playr::youtube::resolve(url, cookies, &no_abort(), &|_| {}).map(|v| v.id);

    assert_eq!(resolved(Some(own.as_path())), Err(BOT_WITH_COOKIES.to_string()));
    assert_eq!(resolved(None), Err(BOT_WITHOUT_COOKIES.to_string()));
    script("tunnel", origin, Some("ERROR: [youtube] abc: Video unavailable"));
    assert_eq!(resolved(Some(own.as_path())), Err("[youtube] abc: Video unavailable".to_string()));
}

#[test]
fn an_error_of_ytdlp_that_is_not_utf8_keeps_its_message() {
    if !in_child("an_error_of_ytdlp_that_is_not_utf8_keeps_its_message") {
        return;
    }
    let (_server, origin) = radio();
    // The apostrophe and the e with an accent of Windows' Western code page.
    let bot = b"WARNING: caf\xe9\nERROR: [youtube] abc: Sign in to confirm you\x92re not a bot. Use --cookies\n";
    script_error_bytes(origin, bot);
    assert_eq!(run_ytdlp(), Err("[youtube] abc: Sign in to confirm you\u{fffd}re not a bot. Use --cookies".to_string()), "off");
    via::turn_on(server_at(HOST)).unwrap();
    assert_eq!(run_ytdlp(), Err(BOT_WITHOUT_COOKIES.to_string()));
    script_error_bytes(origin, b"ERROR: [youtube] abc: Vid\xe9o unavailable\n");
    assert_eq!(run_ytdlp(), Err("[youtube] abc: Vid\u{fffd}o unavailable".to_string()));
}

#[test]
fn a_video_without_formats_is_an_answer_only_while_via_is_off() {
    if !in_child("a_video_without_formats_is_an_answer_only_while_via_is_off") {
        return;
    }
    let (_server, origin) = radio();
    script("tunnel", origin, Some("ERROR: [youtube] abc: Video unavailable"));
    let url = "https://www.youtube.com/watch?v=aB3_-x9Zq0Y";
    let mut bad = Vec::new();
    for on in [false, true] {
        if on {
            via::turn_on(server_at(HOST)).unwrap();
        }
        let before = logged("yt-dlp", "start").len();
        let _ = playr::youtube::resolve(url, None, &no_abort(), &|_| {});
        let runs = logged("yt-dlp", "start")[before..].to_vec();
        expect!(bad, !runs.is_empty(), "on {on}: yt-dlp did not run");
        for run in runs {
            let ignores = run.iter().any(|a| a == "--ignore-no-formats-error");
            expect!(bad, ignores != on, "on {on}: {run:?}");
        }
    }
    finish(bad);
}

// ---------------------------------------------------------------------------------------------
// Reading ahead.

/// 40 MiB, handed out as fast as it is read; counts what was.
struct Endless {
    read: Arc<std::sync::atomic::AtomicUsize>,
    /// Nothing more comes after this many bytes.
    stops_at: usize,
}

impl playr::dash::RangeFetch for Endless {
    fn len(&self) -> u64 {
        40 << 20
    }
    fn open(&self, from: u64, to: u64) -> Result<Box<dyn Read + Send>, String> {
        Ok(Box::new(EndlessBody { read: self.read.clone(), at: from, to, stops_at: self.stops_at }))
    }
}

struct EndlessBody {
    read: Arc<std::sync::atomic::AtomicUsize>,
    at: u64,
    to: u64,
    stops_at: usize,
}

impl Read for EndlessBody {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.at as usize >= self.stops_at {
            std::thread::sleep(Duration::from_millis(20));
        }
        let n = buf.len().min((self.to - self.at) as usize);
        buf[..n].iter_mut().zip(self.at..).for_each(|(b, at)| *b = (at % 251) as u8);
        self.at += n as u64;
        self.read.fetch_add(n, Ordering::SeqCst);
        Ok(n)
    }
}

#[test]
fn more_is_read_ahead_while_via_is_on_and_as_much_as_ever_while_it_is_off() {
    if !in_child("more_is_read_ahead_while_via_is_on_and_as_much_as_ever_while_it_is_off") {
        return;
    }
    // (on, the MiB held; one more piece of 8 KiB waits for its place, and one was read)
    for (on, held) in [(false, 2), (true, 16), (false, 2)] {
        if on {
            via::turn_on(server_at(HOST)).unwrap();
        } else {
            via::turn_off();
        }
        let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fetch = Arc::new(Endless { read: read.clone(), stops_at: usize::MAX });
        let abort = Arc::new(no_abort());
        let mut source = playr::dash::RangeSource::new(fetch, abort.clone());
        let mut first = [0; 300];
        source.read_exact(&mut first).unwrap();
        let expected: Vec<u8> = (0..300).map(|i| (i % 251) as u8).collect();
        assert_eq!(first[..], expected[..], "on {on}");

        let range = (held << 20)..=((held << 20) + 3 * 8192);
        wait_until("reading ahead", Duration::from_secs(30), || read.load(Ordering::SeqCst) >= *range.start());
        std::thread::sleep(Duration::from_millis(500));
        let got = read.load(Ordering::SeqCst);
        assert!(range.contains(&got), "on {on}: {got} bytes, expected {range:?}");
        abort.store(true, Ordering::Relaxed);
    }
}

#[test]
fn a_slow_start_is_gathered_only_while_via_is_on() {
    if !in_child("a_slow_start_is_gathered_only_while_via_is_on") {
        return;
    }
    for on in [false, true] {
        if on {
            via::turn_on(server_at(HOST)).unwrap();
        }
        let fetch = Arc::new(Endless { read: Arc::default(), stops_at: 8192 });
        let abort = Arc::new(no_abort());
        let mut source = playr::dash::RangeSource::new(fetch, abort.clone());
        let started = Instant::now();
        assert!(source.read(&mut [0; 100]).unwrap() > 0);
        let waited = started.elapsed();
        assert_eq!(waited >= Duration::from_millis(2500), on, "on {on}: {waited:?}");
        assert!(waited < Duration::from_secs(10), "on {on}: {waited:?}");
        abort.store(true, Ordering::Relaxed);
    }
}

/// A server on this computer that answers every request with `head` and then sends without end,
/// or `stops_at` bytes and then nothing; counts them.
fn body_server(head: &'static str, stops_at: usize) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let url = format!("http://{}/sound.mp3", listener.local_addr().unwrap());
    let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = sent.clone();
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let count = count.clone();
            std::thread::spawn(move || -> Option<()> {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    conn.read_exact(&mut byte).ok()?;
                    request.push(byte[0]);
                }
                conn.write_all(format!("HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\n{head}\r\n").as_bytes()).ok()?;
                while count.load(Ordering::SeqCst) < stops_at {
                    let piece = [7; 8192];
                    conn.write_all(&piece).ok()?;
                    count.fetch_add(piece.len(), Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_secs(60));
                Some(())
            });
        }
    });
    (url, sent)
}

/// [`body_server`] without an end, whose connection is reset once nothing more is taken from it
/// and `reset` is set; `full` is set when nothing more is taken.
// `gone` is set once the reset is sent.
fn reset_server(head: &'static str, full: Arc<AtomicBool>, reset: Arc<AtomicBool>, gone: Arc<AtomicBool>) -> String {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let url = format!("http://{}/sound.mp3", listener.local_addr().unwrap());
    std::thread::spawn(move || -> Option<()> {
        let (mut conn, _) = listener.accept().ok()?;
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            conn.read_exact(&mut byte).ok()?;
            request.push(byte[0]);
        }
        conn.write_all(format!("HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\n{head}\r\n").as_bytes()).ok()?;
        conn.set_write_timeout(Some(Duration::from_secs(3))).ok()?;
        while conn.write_all(&[7; 8192]).is_ok() {}
        full.store(true, Ordering::SeqCst);
        while !reset.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
        socket2::SockRef::from(&conn).set_linger(Some(Duration::ZERO)).ok()?;
        drop(conn);
        gone.store(true, Ordering::SeqCst);
        Some(())
    });
    url
}

const FILE: &str = "Content-Length: 104857600\r\n";
/// (via on, the head: a file or a broadcast, whether the bigger buffer is used)
const DIRECT: [(bool, &str, bool); 4] = [(false, FILE, false), (true, FILE, true), (true, "", false), (false, "", false)];

fn set_via(on: bool) {
    if on {
        via::turn_on(server_at(HOST)).unwrap();
    } else {
        via::turn_off();
    }
}

#[test]
fn a_direct_file_is_gathered_first_while_via_is_on_and_a_broadcast_never() {
    if !in_child("a_direct_file_is_gathered_first_while_via_is_on_and_a_broadcast_never") {
        return;
    }
    for (on, head, bigger) in DIRECT {
        set_via(on);
        let (url, _) = body_server(head, 8192);
        let abort = Arc::new(no_abort());
        let mut stream = playr::net::open_url(&url, abort.clone(), Box::new(|_| {})).expect("open");
        assert_eq!(stream.finite, head == FILE);
        let started = Instant::now();
        assert!(stream.source.read(&mut [0; 100]).unwrap() > 0);
        let waited = started.elapsed();
        assert_eq!(waited >= Duration::from_millis(2400), bigger, "on {on}, {head:?}: {waited:?}");
        abort.store(true, Ordering::Relaxed);
    }
}

#[test]
fn more_of_a_direct_file_is_downloaded_ahead_while_via_is_on_and_not_of_a_broadcast() {
    if !in_child("more_of_a_direct_file_is_downloaded_ahead_while_via_is_on_and_not_of_a_broadcast") {
        return;
    }
    for (on, head, bigger) in DIRECT {
        set_via(on);
        let (full, reset, gone) = (Arc::new(no_abort()), Arc::new(no_abort()), Arc::new(no_abort()));
        let url = reset_server(head, full.clone(), reset.clone(), gone.clone());
        let abort = Arc::new(no_abort());
        let mut stream = playr::net::open_url(&url, abort.clone(), Box::new(|_| {})).expect("open");
        assert!(stream.source.read(&mut [0; 100]).unwrap() > 0);
        wait_until("playr to take no more", Duration::from_secs(60), || full.load(Ordering::SeqCst));

        // The system holds many megabytes more, or few, as it likes. With the connection reset
        // Windows throws those away, and what can still be read is what playr itself held.
        reset.store(true, Ordering::SeqCst);
        wait_until("the reset to be sent", Duration::from_secs(30), || gone.load(Ordering::SeqCst));
        let mut held = Vec::new();
        let end = stream.source.read_to_end(&mut held).map_err(|e| e.kind());

        if head == FILE {
            assert!(end.is_err(), "on {on}: a file cut short ended as a whole one");
        }
        let least = if bigger { 16 << 20 } else { 2 << 20 };
        // playr holds a number of pieces of at most 8 KiB, and the system may hand over some
        // shorter: seen here 8 to 16 KiB less in 2 MiB.
        assert!(held.len() >= least - least / 16, "on {on}, {head:?}: {} bytes", held.len());
        // On any system: 2 MiB and what the system itself may still hand over (Linux keeps up to
        // 6 MiB) stay below this, and the bigger buffer above it.
        assert_eq!(held.len() >= 12 << 20, bigger, "on {on}, {head:?}: {} bytes", held.len());
        if cfg!(windows) {
            assert!(held.len() <= least + (1 << 20), "on {on}, {head:?}: {} bytes", held.len());
        }
        abort.store(true, Ordering::Relaxed);
    }
}

/// A playlist of segments of 1 s, the first `listed` of them; `ended` for a recording.
fn hls_playlist(listed: usize, ended: bool) -> Vec<u8> {
    let mut playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n".to_string();
    for n in 0..listed {
        playlist += &format!("#EXT-X-DISCONTINUITY\n#EXTINF:1.0,\n/seg{n}.ts\n");
    }
    (playlist + if ended { "#EXT-X-ENDLIST\n" } else { "" }).into_bytes()
}

fn hls_server(playlist: common::hls_server::Route) -> common::hls_server::HlsServer {
    use common::hls_server::{HlsServer, bytes};
    let mut routes = vec![playlist];
    for n in 0..16 {
        routes.push(bytes(&format!("/seg{n}.ts"), "video/mp2t", fixture_bytes(&format!("hls/ts/seg{}.ts", n % 6))));
    }
    HlsServer::start(routes)
}

fn hls_recording() -> common::hls_server::HlsServer {
    use common::hls_server::{PLAYLIST, bytes};
    hls_server(bytes("/index.m3u8", PLAYLIST, hls_playlist(16, true)))
}

fn open_hls(server: &common::hls_server::HlsServer, abort: &Arc<AtomicBool>) -> Box<dyn playr::demux::Demuxer + Send> {
    let location = playr::hls::Location::Url(server.url("/index.m3u8"));
    playr::hls::open(&location, None, &[], false, abort.clone()).expect("open").demuxer
}

/// The segments asked for, once no more have been for longer than a playlist is reloaded after.
fn segments_when_full(server: &common::hls_server::HlsServer) -> Vec<String> {
    let asked = || server.paths().into_iter().filter(|p| p.ends_with(".ts")).collect::<Vec<_>>();
    wait_until("segments to be fetched ahead", Duration::from_secs(20), || asked().len() >= 3);
    let mut before = Vec::new();
    while asked() != before {
        before = asked();
        std::thread::sleep(Duration::from_millis(3000));
    }
    before
}

/// The player does so after it has looked for a keyframe, and that may be at any time.
#[test]
fn a_seek_back_within_the_segment_played_downloads_nothing_twice_however_much_is_ahead() {
    use playr::media::Packet;
    if !in_child("a_seek_back_within_the_segment_played_downloads_nothing_twice_however_much_is_ahead") {
        return;
    }
    let mut bad = Vec::new();
    for on in [false, true] {
        set_via(on);
        let server = hls_recording();
        let abort = Arc::new(no_abort());
        let mut demux = open_hls(&server, &abort);
        let mut play_to = |demux: &mut Box<dyn playr::demux::Demuxer + Send>, secs: f64| loop {
            match demux.next_packet() {
                Ok(Some(Packet::Video { pts, .. })) if pts >= secs => break,
                Ok(Some(_)) => {}
                other => panic!("on {on}: before {secs} s: {:?}", other.map(|p| p.map(|p| p.pts()))),
            }
        };
        play_to(&mut demux, 2.5);
        let full = segments_when_full(&server);
        // Segments 0 to 2 were played, and more are there than without the ones ahead.
        expect!(bad, full.len() >= 5, "on {on}: {full:?}");

        for target in [2.3, 2.6] {
            let landed = demux.seek(target);
            expect!(bad, landed == Ok(2.0), "on {on}: a seek to {target} landed at {landed:?}");
            play_to(&mut demux, 2.5);
            let asked = segments_when_full(&server);
            expect!(bad, asked == full, "on {on}, after a seek to {target}: {asked:?}, before {full:?}");
        }
        let mut once = server.paths().into_iter().filter(|p| p.ends_with(".ts")).collect::<Vec<_>>();
        let all = once.len();
        once.sort();
        once.dedup();
        expect!(bad, once.len() == all, "on {on}: a segment was asked for twice: {:?}", server.paths());
        abort.store(true, Ordering::Relaxed);
    }
    finish(bad);
}

#[test]
fn no_more_of_a_live_stream_is_fetched_ahead_while_via_is_on() {
    use common::hls_server::{PLAYLIST, dynamic};
    if !in_child("no_more_of_a_live_stream_is_fetched_ahead_while_via_is_on") {
        return;
    }
    for on in [false, true] {
        set_via(on);
        // It starts three segments before the newest; by the first reload many more are listed.
        let server = hls_server(dynamic("/index.m3u8", PLAYLIST, Box::new(|n| hls_playlist(if n == 0 { 5 } else { 16 }, false))));
        let abort = Arc::new(no_abort());
        let mut demux = open_hls(&server, &abort);
        assert!(!demux.info().seekable, "a live stream");
        demux.next_packet().expect("a packet").expect("a packet");

        let asked = segments_when_full(&server);

        // The one played, two ahead, and one more that waits for its place.
        assert!(server.count("/index.m3u8") >= 2, "on {on}: the playlist was not reloaded");
        assert_eq!(asked, ["/seg2.ts", "/seg3.ts", "/seg4.ts", "/seg5.ts"], "on {on}");
        abort.store(true, Ordering::Relaxed);
    }
}

#[test]
fn two_more_hls_segments_are_fetched_ahead_while_via_is_on() {
    if !in_child("two_more_hls_segments_are_fetched_ahead_while_via_is_on") {
        return;
    }
    let mut fetched = Vec::new();
    for on in [false, true] {
        set_via(on);
        let server = hls_recording();
        let abort = Arc::new(no_abort());
        let mut demux = open_hls(&server, &abort);
        demux.next_packet().expect("a packet").expect("a packet");
        fetched.push(segments_when_full(&server).len());
        abort.store(true, Ordering::Relaxed);
    }
    // The one played, those ahead, and at most one more that waits for its place.
    assert!((3..=4).contains(&fetched[0]), "{fetched:?}");
    assert_eq!(fetched[1], fetched[0] + 2, "{fetched:?}");
}

// ---------------------------------------------------------------------------------------------
// Asking only by one route.

#[test]
fn a_page_asked_for_by_one_route_is_not_asked_for_by_another() {
    if !in_child("a_page_asked_for_by_one_route_is_not_asked_for_by_another") {
        return;
    }
    // On this computer's own network address, which a direct request would reach.
    let Some(site) = own_ip::OwnServer::start(vec![own_ip::route("/page", "text/html", b"the page".to_vec(), false, true)]) else {
        eprintln!("skipped: this computer has no network address other than loopback");
        return;
    };
    playr::privacy::set_https_only(false);
    let url = site.url("/page");
    let ask = |route: &str| playr::dash::get_text_on(route, &url, 1000);
    let (port, seen) = plain_server(vec![]);
    script("tunnel", port, None);
    let switched = || Err(via::SWITCHED.to_string());

    assert_eq!(ask(""), Ok("the page".to_string()), "off all along");
    let direct = site.seen().len();

    via::turn_on(server_at(HOST)).unwrap();
    let first = via::route();
    assert_eq!(ask(""), switched(), "turned on");
    assert!(seen.lock().unwrap().is_empty(), "asked through the tunnel");
    assert!(ask(&first).is_ok(), "on all along");
    assert_eq!(seen.lock().unwrap().len(), 1);

    via::turn_on(server_at("other.invalid")).unwrap();
    assert_eq!(ask(&first), switched(), "another server");
    assert_eq!(seen.lock().unwrap().len(), 1, "asked through the other server");

    via::turn_off();
    assert_eq!(ask(&first), switched(), "turned off");
    assert_eq!(site.seen().len(), direct, "asked directly");
}

/// Before the second way to ask, unencrypted, via is switched.
#[test]
fn a_switch_between_two_ways_to_ask_for_a_page_stops_the_second() {
    if !in_child("a_switch_between_two_ways_to_ask_for_a_page_stops_the_second") {
        return;
    }
    let Some(site) = own_ip::OwnServer::start(vec![own_ip::route("/page", "text/html", b"the page".to_vec(), false, true)]) else {
        eprintln!("skipped: this computer has no network address other than loopback");
        return;
    };
    playr::privacy::set_https_only(false);
    let url = site.url("/page");
    for how in ["off", "other"] {
        let seen = new_plain_tunnel(vec![]);
        let route = via::route();
        via::ensure(&no_abort()).unwrap();
        let before = logged("ssh", "connect").len();
        hold(true);
        let asking = std::thread::spawn({
            let (route, url) = (route.clone(), url.clone());
            move || playr::dash::get_text_on(&route, &url, 1000)
        });
        wait_until("https to be asked for", Duration::from_secs(15), || logged("ssh", "connect").len() > before);

        if how == "off" {
            via::turn_off();
        } else {
            via::turn_on(server_at("other.invalid")).unwrap();
        }
        hold(false);

        let result = asking.join().unwrap();
        assert!(result.is_err(), "{how}: {result:?}");
        assert_eq!(seen.lock().unwrap().len(), 0, "{how}: asked unencrypted through the tunnel");
        assert_eq!(logged("ssh", "connect").len(), before + 1, "{how}: asked again through ssh");
        assert_eq!(site.seen(), [], "{how}: asked directly");
    }
}

/// While there is a file `hold`, [`plain_server`] keeps https waiting.
fn hold(on: bool) {
    let file = bin().join("hold");
    if on {
        std::fs::write(file, "").unwrap();
    } else {
        std::fs::remove_file(file).unwrap();
    }
}

#[test]
fn a_switch_while_a_page_is_asked_for_its_links_is_told_as_that() {
    use playr::player::{Player, State};
    if !in_child("a_switch_while_a_page_is_asked_for_its_links_is_told_as_that") {
        return;
    }
    page_server("www.xnxx.com /v", "ERROR: [generic] refused by the test", true);
    let player = Player::new(Box::new(|| {}));
    player.shared.audio.set_volume(0.0);
    player.open("http://www.xnxx.com/v");
    wait_until("yt-dlp to run", Duration::from_secs(40), || runs_for("https://www.xnxx.com/v") == 1);
    let before = https_connects("www.xnxx.com");
    hold(true);
    go();
    wait_until("the page to be asked", Duration::from_secs(20), || https_connects("www.xnxx.com") == before + 1);

    // To another server, not off: a mistake would then ask the real site.
    via::turn_on(server_at("other.invalid")).unwrap();
    hold(false);

    let mut status = player.shared.status();
    wait_until("the lookup to end", Duration::from_secs(40), || {
        status = player.shared.status();
        status.state != State::Loading
    });
    assert_eq!((status.state, status.error.as_deref()), (State::Failed, Some(via::SWITCHED)));
    assert_eq!(https_connects("www.xnxx.com"), before + 1, "asked again");
}

/// What the player hands [`playr::sites::page_by_links`] to fetch with. Over http: the player's
/// own https addresses would need a certificate this computer trusts.
#[test]
fn the_page_getter_asks_by_the_pages_route_alone_and_nothing_once_stopped() {
    if !in_child("the_page_getter_asks_by_the_pages_route_alone_and_nothing_once_stopped") {
        return;
    }
    playr::privacy::set_https_only(false);
    let address = "http://page.invalid/html5player/getvideo/ab12CD/7";
    let asked = "page.invalid /html5player/getvideo/ab12cd/7";
    let answer = "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"hls\":\"https:\\/\\/hls.invalid\\/l.m3u8\"}";
    let json = r#"{"hls":"https:\/\/hls.invalid\/l.m3u8"}"#;
    let mut bad = Vec::new();
    // (what happens after the page was opened, whether it is stopped, the answer, the requests)
    let cases = [
        ("nothing", false, Ok(json.to_string()), vec![asked]),
        ("a stop", true, Err("cancelled".to_string()), vec![]),
        ("a switch to another server", false, Err(via::SWITCHED.to_string()), vec![]),
        ("via turned off", false, Err(via::SWITCHED.to_string()), vec![]),
        ("via turned on after a direct open", false, Err(via::SWITCHED.to_string()), vec![]),
    ];
    for (how, stopped, expected, requests) in cases {
        let seen = new_plain_tunnel(vec![(asked, answer)]);
        if how == "via turned on after a direct open" {
            via::turn_off();
        }
        let route = via::route();
        match how {
            "a switch to another server" => via::turn_on(server_at("other.invalid")).unwrap(),
            "via turned off" => via::turn_off(),
            "via turned on after a direct open" => via::turn_on(server_at(HOST)).unwrap(),
            _ => {}
        }
        let connects = connects_to("page.invalid:80");

        let got = playr::sites::page_getter(route, Arc::new(AtomicBool::new(stopped)))(address);

        expect!(bad, got == expected, "{how}: {got:?}, expected {expected:?}");
        expect!(bad, *seen.lock().unwrap() == requests, "{how}: {:?}", seen.lock().unwrap());
        let through_ssh = connects_to("page.invalid:80") - connects;
        expect!(bad, through_ssh == requests.len(), "{how}: {through_ssh} connections through ssh");
    }
    finish(bad);
}

/// How often ssh was asked to connect to `target`.
fn connects_to(target: &str) -> usize {
    logged("ssh", "connect").iter().filter(|c| c[0] == target).count()
}

/// The player's requests as it makes them, but for https, which would need a certificate this
/// computer trusts: the same addresses are asked over http.
#[test]
fn the_players_addresses_are_asked_by_the_page_s_route_alone() {
    if !in_child("the_players_addresses_are_asked_by_the_page_s_route_alone") {
        return;
    }
    playr::privacy::set_https_only(false);
    let html = "html5player.setEncodedIdVideo('ab12CD'); html5player.setIdCDN('7');";
    let player = "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"hls\":\"https:\\/\\/hls.invalid\\/l.m3u8\"}";
    let list = "HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n\r\n#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION=1280x720\n720.m3u8\n";
    let (first, second) = ("page.invalid /html5player/getvideo/ab12cd/7", "hls.invalid /l.m3u8");
    let failed = || "yt-dlp failed".to_string();
    // (when via is switched, what is asked, whether the page is found)
    for (how, requests, found) in [("never", vec![first, second], true), ("other", vec![first], false), ("off", vec![first], false), ("before", vec![], false)] {
        let seen = new_plain_tunnel(vec![(first, player), (second, list)]);
        let route = via::route();
        if how == "before" {
            via::turn_on(server_at("other.invalid")).unwrap();
        }
        let get = |address: &str| {
            let answer = playr::dash::get_text_on(&route, &address.replacen("https://", "http://", 1), 1000);
            match how {
                "other" => via::turn_on(server_at("other.invalid")).unwrap(),
                "off" => via::turn_off(),
                _ => {}
            }
            answer
        };

        let page = playr::sites::page_by_links(failed(), Ok(html.into()), "https://page.invalid/v", &get);

        assert_eq!(*seen.lock().unwrap(), requests, "{how}");
        assert_eq!(page.map(|p| p.formats.len()), if found { Ok(1) } else { Err(failed()) }, "{how}");
    }
}

/// From the page's text on: the page itself would need a certificate this computer trusts.
#[test]
fn a_direct_link_is_fetched_by_name_through_the_tunnel() {
    if !in_child("a_direct_link_is_fetched_by_name_through_the_tunnel") {
        return;
    }
    new_plain_tunnel(vec![]);
    let html = r#"<a href="https://cdn.invalid/x/video_240p.mp4">low</a><a href="https://cdn2.invalid/video_360p.mp4">"#;
    let none = |address: &str| panic!("asked for {address}");
    let page = playr::sites::page_by_links("yt-dlp failed".into(), Ok(html.into()), "https://www.xnxx.com/v", &none).expect("the links");
    let best = page.default_format().expect("a format").clone();

    let opened = playr::sites::open(&page, &best, Arc::new(no_abort()));

    assert!(opened.is_err(), "there is no such server");
    assert_eq!(logged("ssh", "connect"), [["cdn2.invalid:443"]]);
}

// ---------------------------------------------------------------------------------------------
// Pages with direct links. Their https cannot be had here (no certificate); that playr asks the
// page for it, or does not, shows in what ssh was asked for.

/// How often ssh was asked for `host`'s https.
fn https_connects(host: &str) -> usize {
    logged("ssh", "connect").iter().filter(|c| c[0] == format!("{host}:443")).count()
}

/// A server of one HTML page, and yt-dlp that fails with `error`, with `wait` once there is `go`.
fn page_server(host: &'static str, error: &str, wait: bool) {
    let html = "HTTP/1.0 200 OK\r\nContent-Type: text/html\r\n\r\n<html><body><video></video></body></html>";
    let (port, _) = plain_server(vec![(host, html)]);
    std::fs::write(bin().join("fake.json"), json!({ "ssh": "tunnel", "origin": port, "error": error, "wait": wait }).to_string()).unwrap();
    playr::privacy::set_https_only(false);
    via::turn_on(server_at(HOST)).unwrap();
}

#[test]
fn a_page_is_asked_for_direct_links_only_on_the_two_sites_and_when_ytdlp_failed() {
    use playr::player::State;
    if !in_child("a_page_is_asked_for_direct_links_only_on_the_two_sites_and_when_ytdlp_failed") {
        return;
    }
    let error = "[generic] No video found by the test";
    // (the host, how often its https is asked for: before the page, and for its links)
    for (host, page, asks) in [("www.xnxx.com", "www.xnxx.com /v", 2), ("www.xvideos.com", "www.xvideos.com /v", 2), ("notxnxx.com", "notxnxx.com /v", 1), ("page.invalid", "page.invalid /v", 1)] {
        page_server(page, &format!("ERROR: {error}"), false);

        let result = play(&format!("http://{host}/v"));

        assert_eq!(result, (State::Failed, Some(error.to_string())), "{host}");
        assert_eq!(runs_for(&format!("https://{host}/v")), 1, "{host}: yt-dlp's runs");
        assert_eq!(https_connects(host), asks, "{host}");
        via::turn_off();
        wait_until("the tunnel to close", GONE, || via::connected() == Some(false));
    }

    // yt-dlp found something that cannot be played: its answer holds.
    page_server("www.xnxx.com /w", "", false);
    let mut script: Value = serde_json::from_str(&std::fs::read_to_string(bin().join("fake.json")).unwrap()).unwrap();
    script["answers"] = json!({ "https://www.xnxx.com/w": { "extractor_key": "TestSite", "title": "T", "formats": [] } });
    std::fs::write(bin().join("fake.json"), script.to_string()).unwrap();
    let before = https_connects("www.xnxx.com");
    assert_eq!(play("http://www.xnxx.com/w"), (State::Failed, Some("the page has no video that yt-dlp can find".into())));
    assert_eq!(https_connects("www.xnxx.com"), before + 1, "the page was asked though yt-dlp answered");
}

#[test]
fn a_page_is_not_asked_for_direct_links_after_a_stop_or_a_switch() {
    use playr::player::{Player, State};
    if !in_child("a_page_is_not_asked_for_direct_links_after_a_stop_or_a_switch") {
        return;
    }
    // Not turning via off: were the page asked then, it would be the real one.
    for (i, how) in ["stop", "switch"].into_iter().enumerate() {
        let _ = std::fs::remove_file(bin().join("go"));
        page_server("www.xnxx.com /v", "ERROR: [generic] refused by the test", true);
        let player = Player::new(Box::new(|| {}));
        player.shared.audio.set_volume(0.0);
        player.open("http://www.xnxx.com/v");
        wait_until("yt-dlp to run", Duration::from_secs(40), || runs_for("https://www.xnxx.com/v") == i + 1);
        let before = https_connects("www.xnxx.com");
        match how {
            "stop" => player.stop(),
            _ => via::turn_on(server_at("other.invalid")).unwrap(),
        }
        go();
        wait_until("the lookup to end", Duration::from_secs(40), || !matches!(player.shared.status().state, State::Loading));
        std::thread::sleep(Duration::from_millis(1000));
        assert_eq!(https_connects("www.xnxx.com"), before, "{how}: the page was asked");
        assert_ne!(player.shared.status().state, State::Playing, "{how}");
        via::turn_off();
        wait_until("the tunnel to close", GONE, || via::connected() == Some(false));
    }
}

// ---------------------------------------------------------------------------------------------
// The user's accounts stay direct. The server is on this computer's own network address, which
// playr takes for another computer.

#[test]
fn netflix_and_spotify_reads_go_direct_while_via_is_on() {
    use playr::netflix::{self, Kind, Title};
    if !in_child("netflix_and_spotify_reads_go_direct_while_via_is_on") {
        return;
    }
    let jpeg = fixture_bytes("solid_50x30.jpg");
    let routes = vec![
        own_ip::route("/browse", "text/html", br#"{"authURL":"synthetic-auth"}"#.to_vec(), false, true),
        own_ip::route("/catalog/series/top/search=Show.json", "application/json", br#"{"metas":[]}"#.to_vec(), false, true),
        own_ip::route("/art.jpg", "image/jpeg", jpeg.clone(), false, true),
        own_ip::route("/cover.jpg", "image/jpeg", jpeg, false, true),
        own_ip::route("/text", "text/plain", b"direct text".to_vec(), false, true),
    ];
    let Some(server) = own_ip::OwnServer::start(routes) else {
        eprintln!("skipped: this computer has no network address other than loopback");
        return;
    };
    for name in [netflix::WEB_ENV, netflix::CINEMETA_ENV, netflix::WIKIDATA_ENV, playr::spotify::EMBED_ENV, playr::spotify_browse::WEB_ENV, playr::spotify_browse::API_ENV] {
        // The child runs this one test and has started no thread that reads the environment.
        unsafe { std::env::set_var(name, server.url("").trim_end_matches('/')) };
    }
    playr::privacy::set_https_only(false);
    script("refuse", 0, None);
    via::turn_on(server_at(HOST)).unwrap();
    let cookies = playr::cookies::parse(&cookie_line("netflix.com", "n1", "synthetic-1")).unwrap();
    let title = Title {
        id: 7,
        title: "Show".into(),
        year: None,
        kind: Kind::Series,
        synopsis: String::new(),
        maturity: String::new(),
        seasons: None,
        boxart: None,
    };
    let got = |path: &str| {
        let seen = server.seen();
        seen.iter().any(|s| matches!(s, own_ip::Seen::Get(p) if p.starts_with(path)))
    };

    assert_eq!(playr::dash::get_text_direct(&server.url("/text"), &[], 1000), Ok("direct text".to_string()));
    assert_eq!(playr::dash::get_bytes_direct(&server.url("/text"), &[], 1000), Ok(b"direct text".to_vec()));
    assert!(netflix::fetch_info(&title, 5).is_ok(), "Cinemeta");
    assert!(netflix::fetch_boxart(&server.url("/art.jpg")).is_ok(), "a Netflix picture");
    assert!(playr::spotify_browse::fetch_image(&server.url("/cover.jpg")).is_ok(), "a Spotify picture");
    // The server's answers to these are not usable; that they were asked directly is what counts.
    let _ = netflix::path_evaluator(&[], &cookies);
    assert!(got("/browse") && got("/nq/website/"), "Netflix: {:?}", server.seen());
    let _ = playr::spotify::fetch("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M", Some(&cookies));
    assert!(got("/playlist/"), "a Spotify list: {:?}", server.seen());
    let _ = playr::spotify_browse::refresh_hashes();
    assert!(got("/search"), "Spotify's web player: {:?}", server.seen());
    let before = server.seen().len();
    let _ = playr::spotify_browse::call("any", &json!({}), Some(&cookies));
    assert!(server.seen().len() > before, "a Spotify session");
    assert_eq!(ssh_starts(), 0, "ssh was started for the user's accounts");

    // The same address read the ordinary way does need the tunnel.
    let seen = server.seen().len();
    assert!(playr::dash::get_text(&server.url("/text"), &[], 1000).is_err_and(|e| e.starts_with(VIA)));
    assert_eq!((ssh_starts(), server.seen().len()), (1, seen), "it went out without the tunnel");
}

// ---------------------------------------------------------------------------------------------
// Cookies (all made up).

fn cookie_line(domain: &str, name: &str, value: &str) -> String {
    format!(".{domain}\tTRUE\t/\tTRUE\t0\t{name}\t{value}\n")
}

fn cookie_file(path: &Path, text: &str) -> String {
    std::fs::write(path, text).unwrap();
    path.to_str().unwrap().to_string()
}

#[test]
fn the_cookies_field_is_empty_or_names_a_file_with_youtube_or_google_cookies() {
    let dir = fresh_dir("cookies field");
    let youtube = cookie_file(&dir.join("youtube cookies.txt"), &cookie_line("youtube.com", "n1", "synthetic-1"));
    let google = cookie_file(&dir.join("google.txt"), &(cookie_line("bank.invalid", "n2", "synthetic-2") + &cookie_line("google.com", "n3", "synthetic-3")));
    let bank = cookie_file(&dir.join("bank.txt"), &cookie_line("bank.invalid", "n4", "synthetic-4"));
    let lookalike = cookie_file(&dir.join("lookalike.txt"), &cookie_line("notyoutube.com", "n5", "synthetic-5"));
    let other_format = cookie_file(&dir.join("cookies.json"), "{\"cookies\": []}");
    let empty = cookie_file(&dir.join("empty.txt"), "");
    let missing = dir.join("missing.txt").to_str().unwrap().to_string();
    let none_for_youtube = "that cookies file has no YouTube or Google cookies".to_string();
    let unreadable = "no cookies found; expected a Netscape cookies.txt file (tab-separated)".to_string();
    let cases: Vec<(String, Result<Option<PathBuf>, String>)> = vec![
        ("".into(), Ok(None)),
        (" \t ".into(), Ok(None)),
        ("\"\"".into(), Ok(None)),
        (youtube.clone(), Ok(Some(PathBuf::from(&youtube)))),
        (format!("  \"{youtube}\" "), Ok(Some(PathBuf::from(&youtube)))),
        (google.clone(), Ok(Some(PathBuf::from(&google)))),
        (bank, Err(none_for_youtube.clone())),
        (lookalike, Err(none_for_youtube)),
        (other_format, Err(unreadable.clone())),
        (empty, Err(unreadable)),
    ];
    let mut bad = Vec::new();
    for (field, expected) in cases {
        let actual = via::cookies_from_field(&field);
        expect!(bad, actual == expected, "cookies_from_field({field:?}) = {actual:?}, expected {expected:?}");
    }
    let actual = via::cookies_from_field(&missing);
    // The system's own words follow.
    expect!(bad, actual.as_ref().is_err_and(|e| e.starts_with(&format!("cannot read {missing}: "))), "missing file: {actual:?}");
    finish(bad);
}

#[test]
fn only_the_path_of_the_cookies_file_is_kept_and_none_forgets_it() {
    let dir = fresh_dir("cookies setting");
    let cookies = PathBuf::from(cookie_file(&dir.join("my ęcookies.txt"), &cookie_line("youtube.com", "n1", "synthetic-1")));
    let setting = dir.join("new folder").join("setting.txt");
    assert_eq!(via::load_cookies_path(&setting), None);
    assert_eq!(via::save_cookies_path(&setting, None), Ok(()), "nothing to forget");

    assert_eq!(via::save_cookies_path(&setting, Some(&cookies)), Ok(()));

    assert_eq!(via::load_cookies_path(&setting), Some(cookies.clone()));
    assert_eq!(std::fs::read_to_string(&setting).unwrap(), cookies.to_str().unwrap());

    assert_eq!(via::save_cookies_path(&setting, None), Ok(()));
    assert_eq!((via::load_cookies_path(&setting), setting.exists()), (None, false));
    std::fs::write(&setting, " \r\n").unwrap();
    assert_eq!(via::load_cookies_path(&setting), None, "a blank setting");
}

#[test]
fn ytdlp_gets_only_vias_cookies_while_via_is_on_and_the_general_ones_while_it_is_off() {
    if !in_child("ytdlp_gets_only_vias_cookies_while_via_is_on_and_the_general_ones_while_it_is_off") {
        return;
    }
    let (_server, origin) = radio();
    script("tunnel", origin, Some("ERROR: [youtube] aB3_-x9Zq0Y: refused by the test"));
    let dir = test_dir();
    let general = cookie_file(&dir.join("general.txt"), &cookie_line("youtube.com", "general", "synthetic-general"));
    let own = cookie_file(&dir.join("via.txt"), &(cookie_line("youtube.com", "own", "synthetic-own") + &cookie_line("bank.invalid", "bank", "synthetic-bank")));
    let player = playr::player::Player::new(Box::new(|| {}));
    player.set_cookies(Some(general.into())).unwrap();
    // (on, via's cookies, the cookie value yt-dlp may see)
    let cases = [
        (false, None, Some("synthetic-general")),
        (true, None, None),
        (true, Some(own.clone()), Some("synthetic-own")),
        (true, None, None),
        (false, Some(own), Some("synthetic-general")),
    ];
    let mut bad = Vec::new();
    for (i, (on, own, expected)) in cases.into_iter().enumerate() {
        if on {
            via::turn_on(server_at(HOST)).unwrap();
        } else {
            via::turn_off();
        }
        via::set_cookies(own.clone().map(PathBuf::from));
        let (runs, seen) = (logged("yt-dlp", "start").len(), logged("yt-dlp", "cookies").len());
        let url = format!("https://www.youtube.com/watch?v=aB3_-x9Zq{i}Y");

        let (state, _) = play_in(&player, &url);

        let case = format!("case {i}: on {on}, via's cookies {own:?}");
        let seen: Vec<String> = logged("yt-dlp", "cookies")[seen..].iter().map(|l| l[0].clone()).collect();
        let values: std::collections::BTreeSet<&str> =
            seen.iter().flat_map(|t| t.lines()).filter_map(|l| l.split('\t').nth(6)).collect();
        expect!(bad, state == playr::player::State::Failed, "{case}: {state:?}");
        expect!(bad, logged("yt-dlp", "start").len() > runs, "{case}: yt-dlp did not run");
        expect!(bad, values.iter().copied().eq(expected), "{case}: yt-dlp saw {values:?}, expected {expected:?}");
    }
    finish(bad);
}

#[test]
fn vias_cookies_are_copied_apart_from_the_general_ones() {
    use playr::cookies::{parse, ytdlp_copy, ytdlp_via_copy, ytdlp_via_copy_path};
    if !in_child("vias_cookies_are_copied_apart_from_the_general_ones") {
        return;
    }
    let data = playr::youtube::data_dir().unwrap();
    let (general, own) = (data.join("yt-dlp-cookies.txt"), data.join("yt-dlp-via-cookies.txt"));
    let values = |path: &Path| -> Vec<String> {
        parse(&std::fs::read_to_string(path).unwrap()).unwrap().cookies.into_iter().map(|c| c.value).collect()
    };
    let mixed = cookie_line("youtube.com", "n1", "synthetic-1") + &cookie_line("bank.invalid", "n2", "synthetic-2") + &cookie_line("google.com", "n3", "synthetic-3");
    let bank = parse(&cookie_line("bank.invalid", "n4", "synthetic-4")).unwrap();

    assert_eq!(ytdlp_via_copy_path(), Some(own.clone()));
    assert_eq!(ytdlp_copy(&parse(&cookie_line("youtube.com", "n5", "synthetic-5")).unwrap()), Some(general.clone()));
    assert_eq!(ytdlp_via_copy(&parse(&mixed).unwrap()), Some(own.clone()));
    assert_eq!((values(&general), values(&own)), (vec!["synthetic-5".to_string()], vec!["synthetic-1".to_string(), "synthetic-3".to_string()]));

    assert_eq!(ytdlp_via_copy(&bank), None);
    assert_eq!((own.exists(), values(&general)), (false, vec!["synthetic-5".to_string()]), "a copy from before stayed, or the general one went");
}

#[test]
fn ytdlp_is_not_run_with_the_cookies_of_the_other_route() {
    use playr::cookies::{parse, ytdlp_copy, ytdlp_via_copy};
    if !in_child("ytdlp_is_not_run_with_the_cookies_of_the_other_route") {
        return;
    }
    let (_server, origin) = radio();
    script("tunnel", origin, None);
    let jar = parse(&cookie_line("youtube.com", "n1", "synthetic-1")).unwrap();
    let (general, own) = (ytdlp_copy(&jar).unwrap(), ytdlp_via_copy(&jar).unwrap());
    let mut bad = Vec::new();
    // (via on, via's own copy, allowed)
    for (on, uses_own, allowed) in [(false, false, true), (false, true, false), (true, false, false), (true, true, true)] {
        if on {
            via::turn_on(server_at(HOST)).unwrap();
        }
        let copy = if uses_own { &own } else { &general };
        let before = logged("yt-dlp", "start").len();
        let args = ["-J", "--cookies", copy.to_str().unwrap(), "--", "https://video.invalid/v"];

        let result = playr::youtube::run_quiet(&bin().join(exe_name("yt-dlp")), &args, Duration::from_secs(20), &no_abort());

        let runs = logged("yt-dlp", "start").len() - before;
        let expected = if allowed { (Ok("answer".to_string()), 1) } else { (Err(via::SWITCHED.to_string()), 0) };
        let actual = (result.map(|s| s.trim().to_string()), runs);
        expect!(bad, actual == expected, "on {on}, via's copy {uses_own}: {actual:?}, expected {expected:?}");
    }
    finish(bad);
}

// ---------------------------------------------------------------------------------------------
// The player.

/// Opens `target` and returns the state once loading is over, with the error.
fn play(target: &str) -> (playr::player::State, Option<String>) {
    play_in(&playr::player::Player::new(Box::new(|| {})), target)
}

fn play_in(player: &playr::player::Player, target: &str) -> (playr::player::State, Option<String>) {
    use playr::player::State;
    player.shared.audio.set_volume(0.0);
    player.open(target);
    let mut last = player.shared.status();
    wait_until(&format!("{target} to load"), Duration::from_secs(40), || {
        last = player.shared.status();
        last.source == target && !matches!(last.state, State::Idle | State::Loading)
    });
    (last.state, last.error)
}

#[test]
fn without_the_tunnel_a_remote_address_fails_and_one_on_this_computer_still_plays() {
    use playr::player::State;
    if !in_child("without_the_tunnel_a_remote_address_fails_and_one_on_this_computer_still_plays") {
        return;
    }
    let (server, _) = radio();
    script("refuse", 0, None);
    playr::privacy::set_https_only(false);
    via::turn_on(server_at(HOST)).unwrap();

    let why = "the server refused the user name or key (a key with a passphrase does not work here)";
    assert_eq!(play("http://radio.invalid/stream"), (State::Failed, Some(format!("{VIA}{why}"))));
    assert_eq!(play("https://www.youtube.com/watch?v=aB3_-x9Zq0Y"), (State::Failed, Some(format!("{VIA}{why}"))));
    assert_eq!(logged("yt-dlp", "start"), Vec::<Vec<String>>::new(), "yt-dlp ran without the tunnel");
    let starts = ssh_starts();

    assert_eq!(play(&server.url("/plain.mp3")), (State::Playing, None));
    assert_eq!(ssh_starts(), starts, "an address on this computer asked for a tunnel");
}

#[test]
fn a_remote_stream_plays_through_the_tunnel() {
    use playr::player::State;
    if !in_child("a_remote_stream_plays_through_the_tunnel") {
        return;
    }
    let (_server, origin) = radio();
    script("tunnel", origin, None);
    playr::privacy::set_https_only(false);
    via::turn_on(server_at(HOST)).unwrap();

    assert_eq!(play("http://radio.invalid/stream"), (State::Playing, None));
    assert!(logged("ssh", "connect").iter().any(|c| c == &["radio.invalid:80"]), "{:?}", logged("ssh", "connect"));
}

/// The playlist is on this computer, the station in it is not.
#[test]
fn a_remote_stream_named_by_a_local_playlist_file_plays_through_the_tunnel_too() {
    use playr::player::State;
    if !in_child("a_remote_stream_named_by_a_local_playlist_file_plays_through_the_tunnel_too") {
        return;
    }
    let (_server, origin) = radio();
    script("tunnel", origin, None);
    playr::privacy::set_https_only(false);
    let list = test_dir().join("station.m3u");
    std::fs::write(&list, "#EXTM3U\nhttp://radio.invalid/stream\n").unwrap();
    via::turn_on(server_at(HOST)).unwrap();

    assert_eq!(play(list.to_str().unwrap()), (State::Playing, None));
}
