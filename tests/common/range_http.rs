//! A throw-away HTTP server on 127.0.0.1 that serves files the way YouTube's stream servers do:
//! byte ranges answered with `206 Partial Content` and a `Content-Range` header.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// 206 with `Content-Range`, as it should be.
    Ranged,
    /// Ignores `Range` and sends the whole file with 200.
    IgnoresRange,
    /// 206 but no `Content-Range` header.
    NoContentRange,
    /// `302 Found` to this path (with its query) on the same server; the file is not served.
    Redirect(&'static str),
}

#[derive(Clone, Debug)]
pub struct RangeRequest {
    pub path: String,
    /// Header names lower-cased.
    pub headers: Vec<(String, String)>,
}

impl RangeRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

type Files = Arc<Vec<(String, Mode, Arc<Vec<u8>>)>>;

/// (path, number of the first request to that path refused, HTTP status), as set by
/// [`RangeServer::refuse_from`].
type Refusals = Arc<Mutex<Vec<(String, usize, u16)>>>;

pub struct RangeServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<RangeRequest>>>,
    refusals: Refusals,
}

impl RangeServer {
    /// Serves each `(path, mode, bytes)`; anything else is a 404.
    pub fn start(files: Vec<(&str, Mode, Vec<u8>)>) -> Self {
        let listener = {
            let _ports = super::http::PORTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            TcpListener::bind("127.0.0.1:0").expect("bind test server")
        };
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let files: Files = Arc::new(files.into_iter().map(|(p, m, b)| (p.to_string(), m, Arc::new(b))).collect());
        let refusals: Refusals = Arc::default();
        let (thread_stop, thread_requests, thread_refusals) = (stop.clone(), requests.clone(), refusals.clone());
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if thread_stop.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let (requests, files, refusals) = (thread_requests.clone(), files.clone(), thread_refusals.clone());
                std::thread::spawn(move || handle(conn, &files, &requests, &refusals));
            }
        });
        Self { addr, stop, requests, refusals }
    }

    /// From the `nth` request to `path` on (counting from 0 since the server started, the query
    /// ignored), answers `status` with an empty body instead of the file - the way YouTube's
    /// servers answer once a signed address has expired. `nth` 0 refuses every request from now.
    pub fn refuse_from(&self, path: &str, nth: usize, status: u16) {
        self.refusals.lock().unwrap().push((path.to_string(), nth, status));
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    pub fn requests(&self) -> Vec<RangeRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for RangeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
    }
}

fn read_request(conn: &mut TcpStream) -> Option<RangeRequest> {
    conn.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if conn.read(&mut byte).ok()? == 0 || head.len() > 16 * 1024 {
            return None;
        }
        head.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.split("\r\n");
    let path = lines.next()?.split(' ').nth(1)?.to_string();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Some(RangeRequest { path, headers })
}

/// `bytes=a-b` (inclusive) as `a..b+1`, clipped to the file.
fn range(header: Option<&str>, len: usize) -> (usize, usize) {
    let parsed = header.and_then(|h| h.strip_prefix("bytes=")).and_then(|r| r.split_once('-')).map(|(a, b)| {
        let from = a.parse::<usize>().unwrap_or(0);
        let to = b.parse::<usize>().map_or(len, |b| b + 1);
        (from.min(len), to.min(len))
    });
    parsed.unwrap_or((0, len))
}

fn handle(mut conn: TcpStream, files: &Files, requests: &Mutex<Vec<RangeRequest>>, refusals: &Refusals) {
    let Some(req) = read_request(&mut conn) else { return };
    let path = req.path.split('?').next().unwrap_or("").to_string();
    let earlier = {
        let mut requests = requests.lock().unwrap();
        let earlier = requests.iter().filter(|r| r.path.split('?').next() == Some(path.as_str())).count();
        requests.push(req.clone());
        earlier
    };
    let refusal = refusals.lock().unwrap().iter().find(|(p, nth, _)| *p == path && earlier >= *nth).map(|r| r.2);
    if let Some(status) = refusal {
        let _ = conn.write_all(format!("HTTP/1.0 {status} Refused by test\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").as_bytes());
        return;
    }
    let path = path.as_str();
    let Some((_, mode, bytes)) = files.iter().find(|(p, _, _)| p == path) else {
        let _ = conn.write_all(b"HTTP/1.0 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
        return;
    };
    if let Mode::Redirect(target) = mode {
        let host = req.header("host").unwrap_or_default();
        let head = format!("HTTP/1.0 302 Found\r\nConnection: close\r\nLocation: http://{host}{target}\r\nContent-Length: 0\r\n\r\n");
        let _ = conn.write_all(head.as_bytes());
        return;
    }
    let len = bytes.len();
    let (from, to) = if *mode == Mode::IgnoresRange { (0, len) } else { range(req.header("range"), len) };
    let body = &bytes[from..to.max(from)];
    let head = match mode {
        Mode::Ranged => format!(
            "HTTP/1.0 206 Partial Content\r\nConnection: close\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{}/{len}\r\n\r\n",
            body.len(),
            (from + body.len()).saturating_sub(1)
        ),
        Mode::IgnoresRange => format!("HTTP/1.0 200 OK\r\nConnection: close\r\nContent-Length: {len}\r\n\r\n"),
        Mode::NoContentRange => format!("HTTP/1.0 206 Partial Content\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len()),
        Mode::Redirect(_) => unreachable!("answered above"),
    };
    let _ = conn.write_all(head.as_bytes());
    let _ = conn.write_all(body);
    let _ = conn.flush();
}
