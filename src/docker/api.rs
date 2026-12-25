//! Talks HTTP to the Docker daemon over its unix socket, the named pipe Docker
//! Desktop uses on Windows, or plain TCP.
//!
//! Everything here is called from the one thread that takes the readings, so
//! every wait has a deadline.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

/// Where the daemon is, as DOCKER_HOST spells it.
#[derive(Clone, Debug, PartialEq)]
pub enum Address {
    #[cfg_attr(windows, allow(dead_code))]
    Unix(String),
    Tcp(String),
    #[cfg_attr(not(windows), allow(dead_code))]
    Pipe(String),
}

impl Address {
    /// TLS endpoints are not supported: the daemon kanshi watches is the local
    /// one.
    pub fn parse(host: &str) -> Result<Address, String> {
        match host.split_once("://") {
            Some(("unix", path)) if cfg!(unix) => Ok(Address::Unix(path.into())),
            Some(("tcp", addr)) => Ok(Address::Tcp(addr.into())),
            // npipe:////./pipe/docker_engine is \\.\pipe\docker_engine
            Some(("npipe", path)) if cfg!(windows) => Ok(Address::Pipe(path.replace('/', "\\"))),
            _ => Err(format!("unsupported DOCKER_HOST {host:?}")),
        }
    }
}

#[derive(Debug)]
pub enum Error {
    /// Nobody is there to connect to.
    Absent(String),
    Denied,
    Timeout,
    Status(u16, String),
    /// The connection is of no use any more.
    Broken(String),
    /// A whole answer, but not one that makes sense here.
    Garbled(String),
}

impl Error {
    fn connecting(e: io::Error) -> Error {
        match e.kind() {
            io::ErrorKind::PermissionDenied => Error::Denied,
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Error::Timeout,
            _ => Error::Absent(e.to_string()),
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        match e.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Error::Timeout,
            _ => Error::Broken(e.to_string()),
        }
    }
}

/* ── transport ──────────────────────────────────────────────────────────── */

enum Socket {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    Tcp(TcpStream),
    #[cfg(windows)]
    Pipe(pipe::Pipe),
}

impl Socket {
    fn connect(to: &Address, deadline: Instant) -> io::Result<Socket> {
        let left = left(deadline)?;
        match to {
            #[cfg(unix)]
            Address::Unix(path) => std::os::unix::net::UnixStream::connect(path).map(Socket::Unix),
            Address::Tcp(addr) => {
                let mut last = io::Error::from(io::ErrorKind::NotFound);
                for a in addr.to_socket_addrs()? {
                    match TcpStream::connect_timeout(&a, left) {
                        Ok(s) => return Ok(Socket::Tcp(s)),
                        Err(e) => last = e,
                    }
                }
                Err(last)
            }
            #[cfg(windows)]
            Address::Pipe(path) => pipe::Pipe::open(path, deadline).map(Socket::Pipe),
            #[allow(unreachable_patterns)]
            _ => Err(io::ErrorKind::Unsupported.into()),
        }
    }

    fn set_timeout(&mut self, t: Duration) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Socket::Unix(s) => s.set_read_timeout(Some(t)).and_then(|()| s.set_write_timeout(Some(t))),
            Socket::Tcp(s) => s.set_read_timeout(Some(t)).and_then(|()| s.set_write_timeout(Some(t))),
            #[cfg(windows)]
            Socket::Pipe(p) => {
                p.timeout = t;
                Ok(())
            }
        }
    }

    fn set_nonblocking(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Socket::Unix(s) => s.set_nonblocking(true),
            Socket::Tcp(s) => s.set_nonblocking(true),
            #[cfg(windows)]
            Socket::Pipe(p) => {
                p.timeout = Duration::ZERO;
                Ok(())
            }
        }
    }
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Socket::Unix(s) => s.read(buf),
            Socket::Tcp(s) => s.read(buf),
            #[cfg(windows)]
            Socket::Pipe(p) => p.read(buf),
        }
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Socket::Unix(s) => s.write(buf),
            Socket::Tcp(s) => s.write(buf),
            #[cfg(windows)]
            Socket::Pipe(p) => p.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn left(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() { Err(io::ErrorKind::TimedOut.into()) } else { Ok(left) }
}

#[cfg(windows)]
mod pipe {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::null_mut;
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_PIPE_BUSY};
    use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    /// A named pipe that can give up waiting, which plain file reads cannot.
    pub struct Pipe {
        file: File,
        pub timeout: Duration,
    }

    impl Pipe {
        pub fn open(path: &str, deadline: Instant) -> io::Result<Pipe> {
            loop {
                // The flag keeps the daemon from acting as this user.
                let f =
                    OpenOptions::new().read(true).write(true).security_qos_flags(SECURITY_IDENTIFICATION).open(path);
                match f {
                    Ok(file) => return Ok(Pipe { file, timeout: Duration::from_secs(5) }),
                    // Every instance of the pipe is serving somebody else; one
                    // frees up within milliseconds.
                    Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && Instant::now() < deadline => {
                        sleep(Duration::from_millis(10));
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }

    impl Read for Pipe {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let start = Instant::now();
            loop {
                let mut ready = 0u32;
                let h = self.file.as_raw_handle();
                if unsafe { PeekNamedPipe(h, null_mut(), 0, null_mut(), &mut ready, null_mut()) } == 0 {
                    let e = io::Error::last_os_error();
                    return if e.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) { Ok(0) } else { Err(e) };
                }
                if ready > 0 {
                    return self.file.read(buf);
                }
                if start.elapsed() >= self.timeout {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                sleep(Duration::from_millis(2));
            }
        }
    }

    impl Write for Pipe {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.file.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}

/* ── requests ───────────────────────────────────────────────────────────── */

struct Head {
    status: u16,
    length: Option<usize>,
    chunked: bool,
    api_version: Option<String>,
}

/// One keep-alive connection.
pub struct Conn {
    sock: Socket,
    buf: Vec<u8>,
}

impl Conn {
    pub fn open(to: &Address, deadline: Instant) -> Result<Conn, Error> {
        Ok(Conn { sock: Socket::connect(to, deadline).map_err(Error::connecting)?, buf: Vec::new() })
    }

    pub fn send(&mut self, path: &str, deadline: Instant) -> Result<(), Error> {
        self.sock.set_timeout(left(deadline)?)?;
        Ok(self.sock.write_all(format!("GET {path} HTTP/1.1\r\nHost: docker\r\n\r\n").as_bytes())?)
    }

    /// Reads the answer to the oldest request sent.
    pub fn receive<T: DeserializeOwned>(&mut self, deadline: Instant) -> Result<T, Error> {
        let head = self.head(deadline)?;
        let body = self.body(&head, deadline)?;
        if head.status >= 400 {
            #[derive(serde::Deserialize)]
            struct Failure {
                message: String,
            }
            let why = serde_json::from_slice::<Failure>(&body).map(|f| f.message).unwrap_or_default();
            return Err(Error::Status(head.status, why));
        }
        serde_json::from_slice(&body).map_err(|e| Error::Garbled(format!("unexpected answer: {e}")))
    }

    pub fn get<T: DeserializeOwned>(&mut self, path: &str, deadline: Instant) -> Result<T, Error> {
        self.send(path, deadline)?;
        self.receive(deadline)
    }

    /// The newest API version the daemon speaks, such as "1.54".
    pub fn api_version(&mut self, deadline: Instant) -> Result<Option<String>, Error> {
        self.send("/_ping", deadline)?;
        let head = self.head(deadline)?;
        self.body(&head, deadline)?;
        Ok(head.api_version)
    }

    fn more(&mut self, deadline: Instant) -> Result<(), Error> {
        self.sock.set_timeout(left(deadline)?)?;
        let start = self.buf.len();
        self.buf.resize(start + 16 * 1024, 0);
        let n = self.sock.read(&mut self.buf[start..]);
        self.buf.truncate(start + *n.as_ref().unwrap_or(&0));
        match n {
            Ok(0) => Err(Error::Broken("the connection was closed".into())),
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    fn head(&mut self, deadline: Instant) -> Result<Head, Error> {
        loop {
            let mut slots = [httparse::EMPTY_HEADER; 32];
            let mut r = httparse::Response::new(&mut slots);
            match r.parse(&self.buf) {
                Err(e) => return Err(Error::Broken(format!("not an HTTP answer: {e}"))),
                Ok(httparse::Status::Partial) => {}
                Ok(httparse::Status::Complete(n)) => {
                    let header = |name: &str| {
                        let h = r.headers.iter().find(|h| h.name.eq_ignore_ascii_case(name));
                        h.map(|h| String::from_utf8_lossy(h.value).into_owned())
                    };
                    let head = Head {
                        status: r.code.unwrap_or(0),
                        length: header("content-length").and_then(|v| v.parse().ok()),
                        chunked: header("transfer-encoding").is_some_and(|v| v.contains("chunked")),
                        api_version: header("api-version"),
                    };
                    self.buf.drain(..n);
                    return Ok(head);
                }
            }
            self.more(deadline)?;
        }
    }

    fn body(&mut self, head: &Head, deadline: Instant) -> Result<Vec<u8>, Error> {
        if !head.chunked {
            let Some(len) = head.length else { return Err(Error::Broken("an answer of unknown length".into())) };
            while self.buf.len() < len {
                self.more(deadline)?;
            }
            return Ok(self.buf.drain(..len).collect());
        }
        let mut out = Vec::new();
        let mut at = 0; // consumed so far; the buffer is only shifted once
        loop {
            match httparse::parse_chunk_size(&self.buf[at..]) {
                Err(_) => return Err(Error::Broken("a garbled answer".into())),
                Ok(httparse::Status::Partial) => self.more(deadline)?,
                Ok(httparse::Status::Complete((n, size))) => {
                    let (start, size) = (at + n, size as usize);
                    // Each chunk, the empty last one included, ends in CRLF.
                    while self.buf.len() < start + size + 2 {
                        self.more(deadline)?;
                    }
                    out.extend_from_slice(&self.buf[start..start + size]);
                    at = start + size + 2;
                    if size == 0 {
                        self.buf.drain(..at);
                        return Ok(out);
                    }
                }
            }
        }
    }
}

/* ── events ─────────────────────────────────────────────────────────────── */

/// The daemon's running account of what happens to containers. Nothing waits
/// on it: what has arrived is read whenever a reading is taken.
pub struct Events {
    conn: Conn,
}

/// Percent-encoded {"type":["container"],"event":[…]}. The daemon leaves out
/// everything else, health checks being run first of all.
const FILTERS: &str = "%7B%22type%22%3A%5B%22container%22%5D%2C%22event%22%3A%5B%22create%22%2C%22start%22%2C%22die%22%2C\
%22destroy%22%2C%22rename%22%2C%22pause%22%2C%22unpause%22%2C%22update%22%2C%22health_status%22%2C%22oom%22%5D%7D";

#[derive(serde::Deserialize, Debug, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub struct Event {
    pub action: String,
    pub actor: Actor,
}

#[derive(serde::Deserialize, Debug, PartialEq)]
pub struct Actor {
    #[serde(rename = "ID")]
    pub id: String,
}

impl Events {
    pub fn open(to: &Address, version: &str, deadline: Instant) -> Result<Events, Error> {
        let mut conn = Conn::open(to, deadline)?;
        // As HTTP/1.0 the answer has no chunks to take apart, just lines until
        // the connection ends.
        let request = format!("GET /v{version}/events?filters={FILTERS} HTTP/1.0\r\nHost: docker\r\n\r\n");
        conn.sock.set_timeout(left(deadline)?)?;
        conn.sock.write_all(request.as_bytes())?;
        let head = conn.head(deadline)?;
        if head.status != 200 {
            return Err(Error::Status(head.status, "no events".into()));
        }
        conn.sock.set_nonblocking()?;
        Ok(Events { conn })
    }

    /// What has happened since the last call, or an error once the connection
    /// is gone.
    pub fn drain(&mut self) -> Result<Vec<Event>, Error> {
        let mut chunk = [0u8; 4096];
        loop {
            match self.conn.sock.read(&mut chunk) {
                Ok(0) => return Err(Error::Broken("the daemon went away".into())),
                Ok(n) => self.conn.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }
        let Some(end) = self.conn.buf.iter().rposition(|b| *b == b'\n') else { return Ok(Vec::new()) };
        let whole: Vec<u8> = self.conn.buf.drain(..=end).collect();
        Ok(whole.split(|b| *b == b'\n').filter_map(|l| serde_json::from_slice(l).ok()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_parse_like_docker_host() {
        assert_eq!(Address::parse("tcp://nas:2375"), Ok(Address::Tcp("nas:2375".into())));
        if cfg!(windows) {
            let pipe = Address::parse("npipe:////./pipe/docker_engine");
            assert_eq!(pipe, Ok(Address::Pipe(r"\\.\pipe\docker_engine".into())));
        } else {
            assert_eq!(Address::parse("unix:///run/d.sock"), Ok(Address::Unix("/run/d.sock".into())));
        }
        assert!(Address::parse("ssh://nas").is_err() && Address::parse("/run/d.sock").is_err());
    }
}
