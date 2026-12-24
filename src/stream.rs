//! The live stream: one server-sent event per reading, to every open page.
//!
//! Streams need no thread. The connections are handed over by the HTTP side
//! and written to, without ever blocking, by the thread that takes the
//! readings.
//!
//! All of them share one compressor. Consecutive readings are nearly the same,
//! so each shrinks to a few hundred bytes against the ones before it, and the
//! result can go to everybody as it is because a deflate stream cut at a flush
//! is just bytes. A page that has just joined does not have the earlier
//! readings, so when there is one the compressor forgets them first; the
//! others do not mind.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use flate2::{Compress, Compression, FlushCompress};

/// There is no login, so this is what keeps somebody who can reach the port
/// from opening streams until kanshi runs out of memory. A household's phones
/// and tabs come nowhere near it.
pub const MAX_STREAMS: usize = 32;

/// Something goes out at least this often, or mobile proxies close the stream.
const KEEPALIVE: Duration = Duration::from_secs(25);
/// A browser that cannot take a few kilobytes in this long is gone.
const STUCK: Duration = Duration::from_secs(15);

const HEAD: &str = "HTTP/1.1 200 OK\r\n\
    Content-Type: text/event-stream\r\n\
    Cache-Control: no-cache, no-transform\r\n\
    X-Accel-Buffering: no\r\n\
    X-Content-Type-Options: nosniff\r\n\
    Vary: Accept-Encoding\r\n\
    Connection: close\r\n";
const GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];

/// A page that has just opened its stream.
pub struct Joiner {
    pub conn: TcpStream,
    pub gzip: bool,
}

struct Viewer {
    conn: TcpStream,
    gzip: bool,
    /// What the connection would not take yet, and since when.
    unsent: Vec<u8>,
    stuck: Option<Instant>,
    /// It has not seen what the compressor remembers.
    fresh: bool,
    last_write: Instant,
}

#[derive(Default)]
pub struct Hub {
    viewers: Vec<Viewer>,
    compress: Option<Compress>,
}

impl Hub {
    pub fn len(&self) -> usize {
        self.viewers.len()
    }

    /// Takes on a new page, and gives it the latest reading at once so it does
    /// not have to wait out the interval.
    pub fn join(&mut self, j: Joiner, latest: Option<&[u8]>) {
        let mut v = Viewer {
            conn: j.conn,
            gzip: j.gzip,
            unsent: HEAD.as_bytes().to_vec(),
            stuck: None,
            fresh: true,
            last_write: Instant::now(),
        };
        if v.conn.set_nonblocking(true).is_err() {
            return;
        }
        v.unsent.extend_from_slice(if v.gzip { b"Content-Encoding: gzip\r\n\r\n" } else { b"\r\n" });
        if v.gzip {
            v.unsent.extend_from_slice(&GZIP_HEADER);
        }
        // Without a reading yet, a comment gets the headers out.
        let event = latest.map_or(b": hello\n\n".to_vec(), event);
        if v.gzip {
            self.reset();
            v.unsent.extend_from_slice(&self.deflate(&event));
            // Only this page has seen what was just compressed.
            self.viewers.iter_mut().for_each(|v| v.fresh = true);
        } else {
            v.unsent.extend_from_slice(&event);
        }
        if v.flush() {
            self.viewers.push(v);
        }
    }

    /// Sends a reading to every page that can take it. One that is still busy
    /// with an earlier reading skips this one: a slow phone must not hold up
    /// the rest, nor be fed a backlog.
    pub fn broadcast(&mut self, reading: &[u8]) {
        self.viewers.retain_mut(|v| v.still_there() && v.flush());
        self.send(&event(reading));
    }

    /// What has to be done between readings. Returns when to be called again.
    pub fn tend(&mut self) -> Option<Instant> {
        self.viewers.retain_mut(|v| v.still_there() && v.flush());
        if self.viewers.iter().any(|v| v.unsent.is_empty() && v.last_write.elapsed() >= KEEPALIVE) {
            self.send(b": keepalive\n\n");
        }
        self.viewers
            .iter()
            .map(
                |v| {
                    if v.unsent.is_empty() { v.last_write + KEEPALIVE } else { Instant::now() + Duration::from_secs(1) }
                },
            )
            .min()
    }

    fn send(&mut self, event: &[u8]) {
        let ready = |v: &Viewer| v.unsent.is_empty();
        if self.viewers.iter().any(|v| v.gzip && ready(v)) {
            if self.viewers.iter().any(|v| v.gzip && v.fresh && ready(v)) {
                self.reset();
            }
            let packed = self.deflate(event);
            for v in self.viewers.iter_mut().filter(|v| v.gzip) {
                v.fresh = !ready(v);
                if ready(v) {
                    v.unsent.extend_from_slice(&packed);
                }
            }
        }
        for v in self.viewers.iter_mut().filter(|v| !v.gzip && ready(v)) {
            v.unsent.extend_from_slice(event);
        }
        self.viewers.retain_mut(Viewer::flush);
        if self.viewers.is_empty() {
            self.compress = None;
        }
    }

    fn reset(&mut self) {
        match &mut self.compress {
            Some(c) => c.reset(),
            None => self.compress = Some(Compress::new(Compression::new(4), false)),
        }
    }

    fn deflate(&mut self, event: &[u8]) -> Vec<u8> {
        let c = self.compress.get_or_insert_with(|| Compress::new(Compression::new(4), false));
        let mut out = Vec::with_capacity(event.len() / 4 + 64);
        let start = c.total_in();
        loop {
            let done = (c.total_in() - start) as usize;
            let ok = c.compress_vec(&event[done..], &mut out, FlushCompress::Sync).is_ok();
            // Room left over means the flush is complete.
            if !ok || out.len() < out.capacity() {
                return out;
            }
            out.reserve(out.len());
        }
    }
}

impl Viewer {
    /// Writes what is left to write. False means the page is gone.
    fn flush(&mut self) -> bool {
        while !self.unsent.is_empty() {
            match self.conn.write(&self.unsent) {
                Ok(0) => return false,
                Ok(n) => {
                    self.unsent.drain(..n);
                    self.last_write = Instant::now();
                    self.stuck = None;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    return self.stuck.get_or_insert_with(Instant::now).elapsed() < STUCK;
                }
                Err(_) => return false,
            }
        }
        true
    }

    /// Notices a page that was closed: it has nothing to say after its
    /// request, so the only thing to read is the end.
    fn still_there(&mut self) -> bool {
        let mut buf = [0u8; 256];
        loop {
            match self.conn.read(&mut buf) {
                Ok(0) => return false,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return e.kind() == io::ErrorKind::WouldBlock,
            }
        }
    }
}

fn event(reading: &[u8]) -> Vec<u8> {
    [b"data: ", reading, b"\n\n"].concat()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::eventually;
    use std::net::TcpListener;

    fn pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        (c, l.accept().unwrap().0)
    }

    /// Everything a page has received so far, unpacked.
    fn received(raw: &[u8], gzip: bool) -> String {
        let body = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        if !gzip {
            return String::from_utf8(raw[body..].to_vec()).unwrap();
        }
        let mut out = Vec::new();
        let _ = flate2::read::GzDecoder::new(&raw[body..]).read_to_end(&mut out);
        String::from_utf8(out).unwrap()
    }

    fn read_all(mut c: TcpStream) -> Vec<u8> {
        let mut raw = Vec::new();
        c.read_to_end(&mut raw).unwrap();
        raw
    }

    #[test]
    fn pages_that_join_late_share_the_same_bytes() {
        let mut hub = Hub::default();
        let ((a, a2), (b, b2), (c, c2)) = (pair(), pair(), pair());
        hub.join(Joiner { conn: a2, gzip: true }, None);
        hub.broadcast(b"one");
        hub.broadcast(b"two");
        hub.join(Joiner { conn: b2, gzip: true }, Some(b"two"));
        hub.join(Joiner { conn: c2, gzip: false }, Some(b"two"));
        hub.broadcast(b"three");
        hub.broadcast(b"four");
        assert_eq!(hub.len(), 3);
        drop(hub);
        let late = "data: two\n\ndata: three\n\ndata: four\n\n";
        assert_eq!(received(&read_all(a), true), format!(": hello\n\ndata: one\n\n{late}"));
        assert_eq!(received(&read_all(b), true), late);
        assert_eq!(received(&read_all(c), false), late);
    }

    #[test]
    fn repeated_readings_cost_little() {
        let mut hub = Hub::default();
        let (a, a2) = pair();
        // Digits that do not repeat, as long as a reading of a busy machine.
        let reading: String = (0..4000u64).map(|i| (i * i * 7919 % 1000).to_string()).collect();
        hub.join(Joiner { conn: a2, gzip: true }, None);
        for _ in 0..10 {
            hub.broadcast(reading.as_bytes());
        }
        drop(hub);
        let raw = read_all(a);
        assert_eq!(received(&raw, true).matches("data: ").count(), 10);
        assert!(raw.len() < reading.len() * 2, "{} bytes for ten readings of {}", raw.len(), reading.len());
    }

    #[test]
    fn a_page_that_stops_reading_skips_readings_and_recovers() {
        let mut hub = Hub::default();
        let ((mut slow, slow2), (quick, quick2)) = (pair(), pair());
        hub.join(Joiner { conn: slow2, gzip: true }, None);
        hub.join(Joiner { conn: quick2, gzip: true }, None);
        let reader = std::thread::spawn(move || read_all(quick));
        // Noise, so it fills the socket buffers rather than compressing away.
        let mut n = 1u64;
        let mut noise = || -> String {
            let mut next = || {
                n = n.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (b'!' + (n >> 33) as u8 % 90) as char
            };
            (0..200_000).map(|_| next()).collect()
        };
        let mut sent = 0;
        while hub.viewers[0].unsent.is_empty() {
            hub.broadcast(noise().as_bytes());
            sent += 1;
            assert!(sent < 500);
        }
        hub.broadcast(b"skipped");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut raw = Vec::new();
            let mut buf = [0u8; 65536];
            while let Ok(k) = slow.read(&mut buf) {
                if k == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..k]);
            }
            tx.send(raw).unwrap();
        });
        eventually("the backlog to drain", || {
            hub.tend();
            hub.viewers[0].unsent.is_empty()
        });
        hub.broadcast(b"last");
        drop(hub);
        let slow = received(&rx.recv().unwrap(), true);
        assert!(slow.ends_with("data: last\n\n") && !slow.contains("skipped"));
        let quick = received(&reader.join().unwrap(), true);
        assert!(quick.ends_with("data: skipped\n\ndata: last\n\n"));
    }

    #[test]
    fn closed_pages_are_dropped() {
        let mut hub = Hub::default();
        let (a, a2) = pair();
        hub.join(Joiner { conn: a2, gzip: true }, None);
        assert!(hub.tend().is_some());
        drop(a);
        eventually("the page to be missed", || {
            hub.tend();
            hub.len() == 0
        });
        hub.broadcast(b"to nobody");
        assert!(hub.compress.is_none(), "the compressor is not kept for nobody");
    }
}
