//! Keeps one listener per address the current mode wants, and hands every
//! connection to the server.
//!
//! One thread owns all of them and sleeps in poll(2) until there is a
//! connection, a change of mode, an address that came or went, or a request to
//! stop. On Linux the kernel says when an address changes, so nothing wakes up
//! to look; Windows is looked at every 30 seconds.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::access::{self, Endpoint, Interface, Kind, LOOP4, LOOP6, Link, Mode, url};
use crate::log;
use crate::sys::{self, lock};

/// How long to wait before trying an address that would not bind again, and
/// how often addresses are checked where the kernel does not say.
const RETRY: Duration = Duration::from_secs(30);
/// Interfaces come up in bursts; one look after the burst is enough.
const SETTLE: Duration = Duration::from_secs(1);

/// A mode to switch to, and where to say how it went.
type Switch = (Mode, Sender<Result<(), String>>);

static SIGNALLED: AtomicBool = AtomicBool::new(false);

/// The other threads' side of the listener thread.
#[derive(Clone)]
pub struct Handle {
    port: u16,
    commands: Sender<Switch>,
    wake: Arc<UdpSocket>,
    state: Arc<Mutex<(Mode, Vec<Endpoint>)>>,
}

impl Handle {
    /// Switches to a new mode. It only fails when 127.0.0.1 cannot be bound,
    /// and the mode is then as it was.
    pub fn apply(&self, mode: Mode) -> Result<(), String> {
        let (tx, rx) = channel();
        let _ = self.commands.send((mode, tx));
        let _ = self.wake.send(&[1]);
        rx.recv().unwrap_or_else(|_| Err("kanshi is shutting down".into()))
    }

    /// Stops on Ctrl+C or `docker stop`. A signal handler can do little more
    /// than set a flag and send a byte, so that is all it does.
    pub fn stop_on_signal(&self) {
        static WAKE: OnceLock<Arc<UdpSocket>> = OnceLock::new();
        let _ = WAKE.set(self.wake.clone());
        sys::on_stop(|| {
            SIGNALLED.store(true, Ordering::SeqCst);
            if let Some(w) = WAKE.get() {
                let _ = w.send(&[1]);
            }
        });
    }

    pub fn mode(&self) -> Mode {
        lock(&self.state).0.clone()
    }

    pub fn links(&self) -> Vec<Link> {
        let listening = lock(&self.state).1.clone();
        access::links(&listening, sys::interfaces, self.port)
    }
}

pub struct Listeners {
    port: u16,
    interfaces: fn() -> Vec<Interface>,
    mode: Mode,
    active: Vec<(Endpoint, TcpListener)>,
    /// The last bind error per address, so it is logged once.
    failures: HashMap<IpAddr, String>,
    commands: Receiver<Switch>,
    wake: Arc<UdpSocket>,
    state: Arc<Mutex<(Mode, Vec<Endpoint>)>>,
}

impl Listeners {
    pub fn open(port: u16, mode: Mode) -> Result<(Listeners, Handle), String> {
        Self::open_with(port, mode, sys::interfaces)
    }

    fn open_with(port: u16, mode: Mode, interfaces: fn() -> Vec<Interface>) -> Result<(Listeners, Handle), String> {
        // Connected to itself, so a byte sent from any thread ends the poll.
        let wake = UdpSocket::bind((LOOP4, 0)).and_then(|s| {
            s.connect(s.local_addr()?)?;
            s.set_nonblocking(true)?;
            Ok(Arc::new(s))
        });
        let wake = wake.map_err(|e| format!("cannot open a local socket: {e}"))?;
        let (tx, commands) = channel();
        let state = Arc::new(Mutex::new((mode.clone(), Vec::new())));
        let handle = Handle { port, commands: tx, wake: wake.clone(), state: state.clone() };
        let mut l =
            Listeners { port, interfaces, mode, active: Vec::new(), failures: HashMap::new(), commands, wake, state };
        l.reconcile()?;
        Ok((l, handle))
    }

    /// Opens and closes listeners until they are what the mode wants.
    fn reconcile(&mut self) -> Result<(), String> {
        let ifaces = if self.mode.dynamic() { (self.interfaces)() } else { Vec::new() };
        let want = self.mode.endpoints(&ifaces);
        let port = self.port;
        // Close first: "all" needs 127.0.0.1 released before 0.0.0.0 can take
        // the same port, and the reverse going back.
        self.active.retain(|(ep, _)| {
            let keep = want.contains(ep);
            if !keep && ep.kind != Kind::Local {
                log!("stopped listening on {}", url(ep.addr, port));
            }
            keep
        });
        self.failures.retain(|addr, _| want.iter().any(|ep| ep.addr == *addr));

        let first = lock(&self.state).1.is_empty();
        let mut result = Ok(());
        for ep in want {
            if self.active.iter().any(|(a, _)| *a == ep) {
                continue;
            }
            match sys::listen(SocketAddr::new(ep.addr, port)).and_then(|l| l.set_nonblocking(true).map(|()| l)) {
                Ok(l) => {
                    if !first && ep.kind != Kind::Local {
                        log!("now listening on {}", url(ep.addr, port));
                    }
                    self.failures.remove(&ep.addr);
                    self.active.push((ep, l));
                }
                Err(e) if ep.addr == LOOP4 || ep.addr == access::ANY4 => {
                    result = Err(format!("cannot listen on localhost on port {port}: {e}"));
                }
                // Simply absent on a host with IPv6 turned off.
                Err(_) if ep.addr == LOOP6 || ep.addr == access::ANY6 => {}
                Err(e) => {
                    let e = e.to_string();
                    if self.failures.get(&ep.addr) != Some(&e) {
                        log!("warning: cannot listen on {} yet ({e}); will keep trying", url(ep.addr, port));
                        self.failures.insert(ep.addr, e);
                    }
                }
            }
        }
        *lock(&self.state) = (self.mode.clone(), self.active.iter().map(|a| a.0).collect());
        result
    }

    fn apply(&mut self, mode: Mode) -> Result<(), String> {
        let old = std::mem::replace(&mut self.mode, mode);
        self.reconcile().inspect_err(|_| {
            self.mode = old;
            let _ = self.reconcile();
        })
    }

    /// Serves until the system asks it to stop.
    pub fn run(mut self, mut accept: impl FnMut(TcpStream, SocketAddr)) {
        let addresses = sys::AddressWatch::new();
        let mut look_at: Option<Instant> = None;
        loop {
            if look_at.is_none() && (!self.failures.is_empty() || (addresses.is_none() && self.mode.dynamic())) {
                look_at = Some(Instant::now() + RETRY);
            }
            let mut watched = vec![sys::sock(&*self.wake)];
            watched.extend(addresses.iter().map(|a| a.sock()));
            let fixed = watched.len();
            watched.extend(self.active.iter().map(|(_, l)| sys::sock(l)));
            let timeout = look_at.map(|t| t.saturating_duration_since(Instant::now()));
            let ready = sys::poll(&watched, timeout).unwrap_or_else(|_| {
                std::thread::sleep(Duration::from_millis(100));
                vec![false; watched.len()]
            });

            for (i, (_, l)) in self.active.iter().enumerate() {
                if !ready[fixed + i] {
                    continue;
                }
                loop {
                    match l.accept() {
                        Ok((conn, peer)) => accept(conn, peer),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        // Out of descriptors, most likely: leave the rest
                        // queued rather than spin on them.
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(50));
                            break;
                        }
                    }
                }
            }
            if let Some(a) = addresses.as_ref().filter(|_| ready[1]) {
                a.drain();
                if self.mode.dynamic() {
                    look_at = Some(Instant::now() + SETTLE);
                }
            }
            if SIGNALLED.load(Ordering::SeqCst) {
                return;
            }
            if ready[0] {
                while self.wake.recv(&mut [0; 8]).is_ok() {}
                while let Ok((mode, done)) = self.commands.try_recv() {
                    let _ = done.send(self.apply(mode));
                }
            }
            if look_at.is_some_and(|t| t <= Instant::now()) {
                look_at = None;
                let _ = self.reconcile();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{eventually, free_port};

    fn answers(addr: &str, port: u16) -> bool {
        TcpStream::connect_timeout(&SocketAddr::new(addr.parse().unwrap(), port), Duration::from_millis(300)).is_ok()
    }

    #[test]
    fn modes_switch_while_running() {
        let port = free_port();
        let (l, h) = Listeners::open_with(port, Mode::default(), Vec::new).unwrap();
        std::thread::spawn(move || l.run(|_, _| {}));
        eventually("localhost", || answers("127.0.0.1", port));

        h.apply(Mode::parse("all").unwrap()).unwrap();
        assert!(answers("127.0.0.1", port));
        assert_eq!(h.mode().to_string(), "all");
        h.apply(Mode::default()).unwrap();
        assert!(answers("127.0.0.1", port));
        // The whole of 127/8 is this machine, so on Linux a second address of
        // it stands in for a LAN one: the wildcard answered there.
        if cfg!(target_os = "linux") {
            assert!(!answers("127.0.0.2", port));
        }
        assert_eq!(h.links().len(), 1);
    }

    #[test]
    fn a_port_in_use_is_reported() {
        let taken = TcpListener::bind((LOOP4, 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let err = Listeners::open(port, Mode::default()).err().unwrap();
        assert!(err.contains(&port.to_string()), "{err}");
    }
}
