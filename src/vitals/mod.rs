//! Reads host-wide CPU, memory, disk and network figures.
//!
//! On Linux they come straight out of /proc and /sys. Kanshi runs with
//! `network_mode: host` and without lxcfs, so those report real host values
//! with no special configuration. On Windows they come from the same calls
//! Task Manager uses.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::roots::{self, Resolver, Usage};

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

/// Below this gap the counter deltas are too small to divide by: a 20 ms
/// window turns a routine 2 MB read into a fake 100 MB/s spike.
const MIN_DT: Duration = Duration::from_millis(500);

/// Volume usage moves slowly, and statfs on a network mount that has gone away
/// can block for good with nothing able to cancel it. So it is read once a
/// minute on a thread of its own, and a sample waits this long for it before
/// reporting the previous reading instead.
const VOLUMES_EVERY: Duration = Duration::from_secs(60);
const VOLUMES_WAIT: Duration = Duration::from_secs(2);

/// How often the lists of physical disks and network adapters are looked at
/// again. Plugging one in is rare.
const DEVICES_EVERY: Duration = Duration::from_secs(60);

/* ── payload ────────────────────────────────────────────────────────────── */

/// One reading of the machine. The field names are the contract with
/// web/app.js and with the records in the history.
#[derive(Serialize, Clone, Debug)]
pub struct Sample {
    pub ts: f64,
    pub cpu: Cpu,
    pub memory: Memory,
    pub swap: Swap,
    pub network: RxTx,
    pub diskio: ReadWrite,
    pub filesystems: Vec<Volume>,
    pub uptime: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Cpu {
    pub percent: f64,
    pub cores: Vec<f64>,
    /// Null where the platform has no such thing (Windows keeps no load
    /// average) or no readable sensor.
    pub load: Option<[f64; 3]>,
    pub count: usize,
    pub temp: Option<f64>,
    pub pressure: Option<Pressure>,
}

/// The share of wall time, in percent over the last tick, that work was
/// stalled waiting for a resource. The plain figures mean at least one task
/// was waiting; the "full" ones mean every task was, so nothing got done.
#[derive(Serialize, Clone, Copy, Debug, Default, PartialEq)]
pub struct Pressure {
    pub cpu: f64,
    pub io: f64,
    pub io_full: f64,
    pub mem: f64,
    pub mem_full: f64,
}

#[derive(Serialize, Clone, Copy, Debug, Default)]
pub struct Memory {
    pub total: u64,
    pub used: u64,
    pub available: u64,
    pub cached: u64,
    pub percent: f64,
}

#[derive(Serialize, Clone, Copy, Debug, Default)]
pub struct Swap {
    pub total: u64,
    pub used: u64,
    pub percent: f64,
}

#[derive(Serialize, Clone, Copy, Debug)]
pub struct RxTx {
    pub rx: u64,
    pub tx: u64,
}

#[derive(Serialize, Clone, Copy, Debug)]
pub struct ReadWrite {
    pub read: u64,
    pub write: u64,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Volume {
    pub label: String,
    pub path: String,
    pub total: u64,
    pub used: u64,
    pub free: u64,
    pub percent: f64,
}

/* ── reader ─────────────────────────────────────────────────────────────── */

/// Owns the baselines every rate is measured against, so it belongs to the
/// one thread that samples.
pub struct Reader {
    sys: platform::Sys,
    cpu: Vec<CpuTimes>,
    cpu_at: Option<Instant>,
    cores: Vec<f64>,
    net: Rate,
    disk: Rate,
    volumes: Volumes,
}

/// Counters of one core, in whatever unit the platform uses.
#[derive(Clone, Copy, Default)]
pub struct CpuTimes {
    busy: u64,
    total: u64,
}

impl Reader {
    pub fn new(roots: Arc<Resolver>) -> Reader {
        Reader {
            sys: platform::Sys::new(),
            cpu: Vec::new(),
            cpu_at: None,
            cores: Vec::new(),
            net: Rate::default(),
            disk: Rate::default(),
            volumes: Volumes::new(roots, roots::usage),
        }
    }

    /// Takes new baselines, so the next sample covers the time since now
    /// rather than since whenever somebody last looked.
    pub fn prime(&mut self) {
        self.cpu_at = None;
        self.cpu_cores();
        self.net.update(self.sys.network());
        self.disk.update(self.sys.disk());
        self.sys.pressure(Instant::now());
    }

    pub fn sample(&mut self) -> Sample {
        let filesystems = self.volumes.read();
        self.cpu_cores();
        let cores = self.cores.clone();
        let (memory, swap) = self.sys.memory();
        let net = self.net.update(self.sys.network());
        let disk = self.disk.update(self.sys.disk());
        Sample {
            ts: (unix_time() * 1000.0).round() / 1000.0,
            cpu: Cpu {
                percent: if cores.is_empty() { 0.0 } else { round1(cores.iter().sum::<f64>() / cores.len() as f64) },
                count: cores.len(),
                cores,
                load: self.sys.load(),
                temp: self.sys.temperature(),
                pressure: self.sys.pressure(Instant::now()),
            },
            memory,
            swap,
            network: RxTx { rx: net[0], tx: net[1] },
            diskio: ReadWrite { read: disk[0], write: disk[1] },
            filesystems,
            uptime: self.sys.uptime(),
        }
    }

    /// Brings `cores` up to date with the use since the last call. A window
    /// too short to divide by leaves it as it was.
    fn cpu_cores(&mut self) {
        if self.cpu_at.is_some_and(|t| t.elapsed() < MIN_DT) {
            return;
        }
        let first = self.cpu_at.is_none();
        let now = self.sys.cpu();
        self.cores.clear();
        // When a core came or went there is nothing to compare for one tick.
        let same = !first && self.cpu.len() == now.len();
        self.cores.extend(now.iter().enumerate().map(|(i, n)| match same.then(|| self.cpu[i]) {
            Some(p) => busy_percent(n.busy.saturating_sub(p.busy), n.total.saturating_sub(p.total)),
            None => 0.0,
        }));
        self.cpu = now;
        self.cpu_at = Some(Instant::now());
    }
}

/* ── volumes ────────────────────────────────────────────────────────────── */

type UsageFn = fn(&str) -> Option<Usage>;

struct Volumes {
    roots: Arc<Resolver>,
    usage: UsageFn,
    last: Vec<Volume>,
    at: Option<Instant>,
    /// Set while a reading is under way.
    pending: Option<Receiver<Vec<Volume>>>,
}

impl Volumes {
    fn new(roots: Arc<Resolver>, usage: UsageFn) -> Volumes {
        Volumes { roots, usage, last: Vec::new(), at: None, pending: None }
    }

    /// A fresh reading when one is due and comes back in time, otherwise the
    /// last there is.
    fn read(&mut self) -> Vec<Volume> {
        let mut wait = Duration::ZERO;
        if self.pending.is_none() && self.at.is_none_or(|t| t.elapsed() >= VOLUMES_EVERY) {
            let (tx, rx) = channel();
            let (roots, usage) = (self.roots.clone(), self.usage);
            if thread::Builder::new().name("volumes".into()).spawn(move || tx.send(volumes(&roots, usage))).is_ok() {
                self.pending = Some(rx);
                self.at = Some(Instant::now());
                wait = VOLUMES_WAIT;
            }
        }
        if let Some(rx) = &self.pending
            && let Ok(list) = rx.recv_timeout(wait)
        {
            self.last = list;
            self.pending = None;
        }
        self.last.clone()
    }
}

/// Usage of each storage root's volume. Roots that share one — C:\ and the
/// profile folder on it — get one meter, labelled with the first of them.
fn volumes(roots: &Resolver, usage: UsageFn) -> Vec<Volume> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for root in roots.roots().iter() {
        let Some(u) = usage(&root.path).filter(|u| u.total > 0 && !seen.contains(&u.volume)) else { continue };
        seen.push(u.volume);
        out.push(Volume {
            label: root.label.clone(),
            path: root.path.clone(),
            total: u.total,
            used: u.used,
            free: u.free,
            // Of what is usable, as df has it: blocks reserved for root are
            // in neither figure.
            percent: percent(u.used, u.used + u.free),
        });
    }
    out
}

/* ── shared arithmetic ──────────────────────────────────────────────────── */

/// A pair of byte counters turned into bytes per second.
#[derive(Default)]
struct Rate {
    prev: Option<(Instant, [u64; 2])>,
    held: [u64; 2],
}

impl Rate {
    fn update(&mut self, now: Option<[u64; 2]>) -> [u64; 2] {
        self.update_at(now, Instant::now())
    }

    fn update_at(&mut self, now: Option<[u64; 2]>, at: Instant) -> [u64; 2] {
        let Some(now) = now else { return [0, 0] };
        if let Some((then, was)) = self.prev {
            let dt = at.saturating_duration_since(then);
            if dt < MIN_DT {
                return self.held;
            }
            // Counters start over when an adapter or disk goes away, so one
            // that went backwards reads zero rather than an absurd spike.
            let per_second = |i: usize| (now[i].saturating_sub(was[i]) as f64 / dt.as_secs_f64()) as u64;
            self.held = [per_second(0), per_second(1)];
        }
        self.prev = Some((at, now));
        self.held
    }
}

fn busy_percent(busy: u64, all: u64) -> f64 {
    if all == 0 { 0.0 } else { round1((busy as f64 / all as f64 * 100.0).min(100.0)) }
}

fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 { 0.0 } else { round1(part as f64 / whole as f64 * 100.0) }
}

fn memory_figures(total: u64, available: u64, cached: u64) -> Memory {
    let available = available.min(total);
    let used = total - available;
    Memory { total, used, available, cached, percent: percent(used, total) }
}

pub fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

pub fn unix_time() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn auto() -> Arc<Resolver> {
        Arc::new(Resolver::new(vec!["auto".into()], String::new()))
    }

    #[test]
    fn a_sample_looks_like_a_machine() {
        let mut r = Reader::new(auto());
        r.prime();
        thread::sleep(MIN_DT);
        let s = r.sample();
        assert!(s.cpu.count > 0 && s.cpu.cores.len() == s.cpu.count);
        assert!(s.cpu.cores.iter().all(|c| (0.0..=100.0).contains(c)), "{:?}", s.cpu.cores);
        assert!(s.memory.total > 0 && s.memory.used <= s.memory.total);
        assert!(s.uptime > 0 && !s.filesystems.is_empty());
    }

    // The rates may well be zero on a quiet machine, but the counters behind
    // them are totals since boot: any running machine has read from its disk.
    #[test]
    fn counters_are_live() {
        let mut sys = platform::Sys::new();
        assert!(sys.network().is_some());
        assert!(sys.disk().is_some_and(|d| d[0] + d[1] > 0) || std::env::var_os("CI").is_some());
    }

    #[test]
    fn rates_hold_through_a_short_window_and_never_go_negative() {
        let mut r = Rate::default();
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        assert_eq!(r.update_at(Some([1000, 0]), at(0)), [0, 0]);
        assert_eq!(r.update_at(Some([3000, 500]), at(1000)), [2000, 500]);
        assert_eq!(r.update_at(Some([9000, 900]), at(1100)), [2000, 500], "too soon to divide by");
        assert_eq!(r.update_at(Some([10, 1500]), at(2000)), [0, 1000], "the first counter started over");
        assert_eq!(r.update_at(None, at(3000)), [0, 0]);
    }

    // A network mount that has gone away can hang statfs for good. Sampling
    // must go on, with the last volume reading, rather than hang with it.
    #[test]
    fn a_hung_volume_keeps_the_last_reading() {
        static USED: AtomicU64 = AtomicU64::new(40);
        static HANG: Mutex<()> = Mutex::new(());
        static READS: AtomicU64 = AtomicU64::new(0);
        fn usage(_: &str) -> Option<Usage> {
            READS.fetch_add(1, Ordering::SeqCst);
            drop(HANG.lock());
            let used = USED.load(Ordering::SeqCst);
            Some(Usage { total: 100, used, free: 100 - used, volume: 1 })
        }
        let mut v = Volumes::new(auto(), usage);
        assert_eq!(v.read()[0].percent, 40.0);
        assert_eq!(v.read().len(), 1, "roots on one volume share a meter");
        let before = READS.load(Ordering::SeqCst);

        let hang = HANG.lock().unwrap();
        USED.store(70, Ordering::SeqCst);
        v.at = Instant::now().checked_sub(VOLUMES_EVERY);
        let start = Instant::now();
        assert_eq!(v.read()[0].percent, 40.0);
        assert!(start.elapsed() >= VOLUMES_WAIT / 2);
        let start = Instant::now();
        assert_eq!(v.read()[0].percent, 40.0);
        assert!(start.elapsed() < VOLUMES_WAIT / 2, "waits only once");
        assert_eq!(READS.load(Ordering::SeqCst), before + 1, "and reads only once");

        drop(hang);
        crate::testing::eventually("the new reading", || v.read()[0].percent == 70.0);
    }
}
