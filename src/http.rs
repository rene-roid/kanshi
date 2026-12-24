//! A small HTTP/1.1 server, as much of one as a single page needs.
//!
//! Every connection gets a thread that lives for a few requests and goes away:
//! the page asks for everything at once when it opens and then only listens to
//! its live stream, which is handed over to stream.rs and needs no thread.

use std::borrow::Cow;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use flate2::Compression;
use flate2::write::GzEncoder;
use serde::Serialize;

const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 64 * 1024;
/// How long a request may take to arrive, and a response to leave.
const REQUEST_TIME: Duration = Duration::from_secs(10);
const WRITE_TIME: Duration = Duration::from_secs(15);
/// How long a connection is kept for another request. A page load is over in
/// less, and an idle connection is a thread.
const IDLE_TIME: Duration = Duration::from_secs(5);
/// Connections beyond this are turned away. There is no login, so this is what
/// keeps anybody who can reach the port from using up the machine's threads.
const MAX_CONNECTIONS: usize = 64;

#[derive(Debug, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    query: String,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub http_1_0: bool,
    /// Who is asking, and the address of this machine they connected to.
    pub peer: Option<IpAddr>,
    pub local: Option<IpAddr>,
}

impl Request {
    pub fn header(&self, name: &str) -> &str {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map_or("", |(_, v)| v)
    }

    /// A decoded query parameter, or "".
    pub fn param(&self, name: &str) -> String {
        let found = self.query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == name);
        found.map_or(String::new(), |(_, v)| decode(v))
    }

    pub fn number<T: std::str::FromStr>(&self, name: &str) -> Option<T> {
        self.param(name).parse().ok()
    }

    pub fn accepts_gzip(&self) -> bool {
        self.header("accept-encoding").contains("gzip")
    }

    #[cfg(test)]
    pub fn new(method: &str, url: &str, headers: &[(&str, &str)], body: &str) -> Request {
        let (path, query) = url.split_once('?').unwrap_or((url, ""));
        Request {
            method: method.into(),
            path: path.into(),
            query: query.into(),
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: body.into(),
            http_1_0: false,
            peer: Some(crate::access::LOOP4),
            local: Some(crate::access::LOOP4),
        }
    }
}

/// Undoes %XX and "+". A path on Linux can hold any bytes; ones that are not
/// UTF-8 cannot be asked for, as they could not be shown either.
fn decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let mut b = s.bytes();
    while let Some(c) = b.next() {
        out.push(match c {
            b'+' => b' ',
            b'%' => {
                let hex = |c: Option<u8>| (c? as char).to_digit(16);
                let mut ahead = b.clone();
                match (hex(ahead.next()), hex(ahead.next())) {
                    (Some(hi), Some(lo)) => {
                        b = ahead;
                        (hi << 4 | lo) as u8
                    }
                    _ => b'%',
                }
            }
            c => c,
        });
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(&'static str, Cow<'static, str>)>,
    pub body: Cow<'static, [u8]>,
}

impl Response {
    pub fn new(status: u16, kind: &'static str, body: impl Into<Cow<'static, [u8]>>) -> Response {
        Response { status, headers: vec![("Content-Type", kind.into())], body: body.into() }
    }

    /// A refusal in words the page can show as they are.
    pub fn error(status: u16, message: impl std::fmt::Display) -> Response {
        Response::new(status, "text/plain; charset=utf-8", format!("{message}\n").into_bytes())
    }

    pub fn json(req: &Request, v: &impl Serialize) -> Response {
        match serde_json::to_vec(v) {
            Ok(body) => Response::raw_json(req, body),
            Err(e) => Response::error(500, e),
        }
    }

    pub fn raw_json(req: &Request, mut body: Vec<u8>) -> Response {
        // Below a packet or so the header costs what compression saves.
        let small = body.len() >= 1024 && req.accepts_gzip();
        if small {
            let mut gz = GzEncoder::new(Vec::with_capacity(body.len() / 4), Compression::fast());
            let _ = gz.write_all(&body);
            body = gz.finish().unwrap_or_default();
        }
        let mut r = Response::new(200, "application/json", body);
        r.set("Cache-Control", "no-cache");
        r.set("Vary", "Accept-Encoding");
        if small {
            r.set("Content-Encoding", "gzip");
        }
        r
    }

    pub fn set(&mut self, name: &'static str, value: impl Into<Cow<'static, str>>) {
        self.headers.push((name, value.into()));
    }
}

/// What a handler makes of a request.
pub enum Reply {
    Response(Response),
    /// The connection itself, headers and all, is somebody else's now.
    Take(Box<dyn FnOnce(TcpStream) + Send>),
}

impl From<Response> for Reply {
    fn from(r: Response) -> Reply {
        Reply::Response(r)
    }
}

/// Serves one accepted connection on a thread of its own.
pub fn spawn(conn: TcpStream, peer: IpAddr, handler: impl Fn(&Request) -> Reply + Send + 'static) {
    static OPEN: AtomicUsize = AtomicUsize::new(0);
    struct Slot;
    impl Drop for Slot {
        fn drop(&mut self) {
            OPEN.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let full = OPEN.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS;
    let slot = Slot;
    if full {
        return; // dropping the connection closes it
    }
    let _ = std::thread::Builder::new().name("http".into()).stack_size(256 * 1024).spawn(move || {
        let _slot = slot;
        let _ = serve(conn, peer, handler);
    });
}

fn serve(mut conn: TcpStream, peer: IpAddr, handler: impl Fn(&Request) -> Reply) -> io::Result<()> {
    // Windows hands the listener's non-blocking mode down.
    conn.set_nonblocking(false)?;
    conn.set_write_timeout(Some(WRITE_TIME))?;
    let local = conn.local_addr().ok().map(|a| a.ip().to_canonical());
    let mut buf = Vec::with_capacity(2048);
    let mut wait = REQUEST_TIME;
    loop {
        let mut req = match read_request(&mut conn, &mut buf, wait) {
            Ok(Some(req)) => req,
            Ok(None) => break,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                write_response(&mut conn, &Response::error(400, e), false, true)?;
                break;
            }
            Err(e) => return Err(e),
        };
        req.peer = Some(peer.to_canonical());
        req.local = local;
        let last = req.header("connection").eq_ignore_ascii_case("close");
        match handler(&req) {
            Reply::Response(r) => write_response(&mut conn, &r, req.method == "HEAD", last)?,
            Reply::Take(f) => {
                f(conn);
                return Ok(());
            }
        }
        if last {
            break;
        }
        wait = IDLE_TIME;
    }
    let _ = conn.shutdown(Shutdown::Write);
    Ok(())
}

/// Reads one request, leaving whatever follows it in `buf`. None is a
/// connection that ended, or went quiet, between requests.
fn read_request(conn: &mut TcpStream, buf: &mut Vec<u8>, wait: Duration) -> io::Result<Option<Request>> {
    let bad = |why: &str| Err(io::Error::new(io::ErrorKind::InvalidData, why.to_string()));
    let mut deadline = Instant::now() + wait;
    let mut head = None;
    loop {
        if head.is_none() && !buf.is_empty() {
            let mut slots = [httparse::EMPTY_HEADER; 64];
            let mut parsed = httparse::Request::new(&mut slots);
            match parsed.parse(buf) {
                Err(e) => return bad(&format!("bad request: {e}")),
                Ok(httparse::Status::Partial) if buf.len() > MAX_HEAD => return bad("the request is too long"),
                Ok(httparse::Status::Partial) => {}
                Ok(httparse::Status::Complete(n)) => {
                    let target = parsed.path.unwrap_or("/");
                    let (path, query) = target.split_once('?').unwrap_or((target, ""));
                    let mut req = Request {
                        method: parsed.method.unwrap_or("").to_string(),
                        path: decode(&path.replace('+', "%2B")),
                        query: query.to_string(),
                        http_1_0: parsed.version == Some(0),
                        ..Request::default()
                    };
                    for h in parsed.headers.iter() {
                        req.headers.push((h.name.to_string(), String::from_utf8_lossy(h.value).trim().to_string()));
                    }
                    if !req.header("transfer-encoding").is_empty() {
                        return bad("send a Content-Length instead");
                    }
                    let len = match req.header("content-length") {
                        "" => 0,
                        v => match v.parse::<usize>() {
                            Ok(len) if len <= MAX_BODY => len,
                            _ => return bad("the request is too long"),
                        },
                    };
                    if len > 0 && req.header("expect").eq_ignore_ascii_case("100-continue") {
                        conn.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
                    }
                    buf.drain(..n);
                    head = Some((req, len));
                }
            }
        }
        if let Some((req, len)) = &mut head
            && buf.len() >= *len
        {
            req.body = buf.drain(..*len).collect();
            return Ok(head.map(|(r, _)| r));
        }

        let left = deadline.saturating_duration_since(Instant::now());
        let quiet = buf.is_empty() && head.is_none();
        if left.is_zero() {
            return if quiet { Ok(None) } else { Err(io::ErrorKind::TimedOut.into()) };
        }
        conn.set_read_timeout(Some(left))?;
        let mut chunk = [0u8; 2048];
        match conn.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(n) => {
                if quiet {
                    // The first byte of a request starts its own clock.
                    deadline = Instant::now() + REQUEST_TIME;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn write_response(conn: &mut TcpStream, r: &Response, head_only: bool, last: bool) -> io::Result<()> {
    let mut out = Vec::with_capacity(512 + if head_only { 0 } else { r.body.len() });
    let _ = write!(out, "HTTP/1.1 {} {}\r\n", r.status, reason(r.status));
    for (name, value) in &r.headers {
        let _ = write!(out, "{name}: {value}\r\n");
    }
    if r.status != 304 {
        let _ = write!(out, "Content-Length: {}\r\n", r.body.len());
    }
    out.extend_from_slice(b"X-Content-Type-Options: nosniff\r\n");
    out.extend_from_slice(if last { b"Connection: close\r\n\r\n" } else { b"\r\n" });
    if !head_only {
        out.extend_from_slice(&r.body);
    }
    conn.write_all(&out)
}

pub fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn talk(input: &[u8]) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (conn, peer) = l.accept().unwrap();
        spawn(conn, peer.ip(), |r| {
            let text = format!("{} {} q={} body={}", r.method, r.path, r.param("q"), String::from_utf8_lossy(&r.body));
            Response::new(200, "text/plain", text.into_bytes()).into()
        });
        c.write_all(input).unwrap();
        c.shutdown(Shutdown::Write).unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn requests_can_share_a_connection() {
        let out = talk(
            b"GET /a%20b+c?x=1&q=caf%C3%A9+%2B%zz HTTP/1.1\r\nHost: x\r\n\r\n\
              POST /p HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhello\
              HEAD /h HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\nGET /never HTTP/1.1\r\n\r\n",
        );
        assert!(out.contains("GET /a b+c q=café +%zz body="), "{out}");
        assert!(out.contains("POST /p q= body=hello"), "{out}");
        assert_eq!(out.matches("HTTP/1.1 200 OK").count(), 3, "{out}");
        assert!(!out.contains("HEAD /h") && !out.contains("never"), "{out}");
    }

    #[test]
    fn nonsense_is_refused() {
        for bad in [
            &b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03 hello over TLS\r\n\r\n"[..],
            b"POST / HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n",
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        ] {
            assert!(talk(bad).starts_with("HTTP/1.1 400 "));
        }
        let long = [b"GET / HTTP/1.1\r\nCookie: ".to_vec(), vec![b'a'; MAX_HEAD + 1]].concat();
        assert!(talk(&long).starts_with("HTTP/1.1 400 "));
        assert_eq!(talk(b"GET / HT"), "", "half a request gets no answer");
    }

    #[test]
    fn large_json_is_compressed_when_asked_for() {
        let big = vec!["the same words again"; 200];
        let plain = Response::json(&Request::new("GET", "/", &[], ""), &big);
        let gz = Response::json(&Request::new("GET", "/", &[("Accept-Encoding", "gzip, br")], ""), &big);
        assert!(gz.body.len() * 10 < plain.body.len());
        assert!(gz.headers.contains(&("Content-Encoding", "gzip".into())));
        let mut text = String::new();
        flate2::read::GzDecoder::new(&gz.body[..]).read_to_string(&mut text).unwrap();
        assert_eq!(text.as_bytes(), &plain.body[..]);
    }
}
