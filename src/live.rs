//! The one thread that takes readings.
//!
//! It takes one every few seconds while a browser is connected and hands it to
//! every open page. With nobody watching it only wakes to add to the history,
//! and with that off it does not wake at all. The rest of kanshi leaves it
//! notes in `Desk` and wakes it.

use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::Settings;
use crate::docker::{self, Machine, Report};
use crate::history;
use crate::log;
use crate::roots::Resolver;
use crate::storage::{Scanner, Status};
use crate::stream::{Hub, Joiner, MAX_STREAMS};
use crate::sys::lock;
use crate::vitals::{self, Sample, unix_time};

/// One reading, as it is pushed to the page. The storage map is only in here
/// with what is being walked: the page asks for the folder it shows again when
/// a walk finishes.
#[derive(Serialize)]
pub struct Frame {
    pub vitals: Sample,
    pub docker: Report,
    pub storage: Status,
}

/// Rates are taken against the last reading. One that is older than this, and
/// than readings are apart anyway, says more about earlier than about now, so
/// another is taken first.
const TOO_OLD: Duration = Duration::from_secs(45);
/// And then this much later the real one.
const APART: Duration = Duration::from_millis(500);

pub struct Live {
    pub settings: Mutex<Settings>,
    pub history: Mutex<History>,
    pub history_interval: Duration,
    pub idle_timeout: Duration,
    pub scanner: Arc<Scanner>,
    desk: Mutex<Desk>,
    woken: Condvar,
}

#[derive(Default)]
pub struct History {
    pub store: Option<history::Store>,
    /// Why it is not being kept, though it should be.
    pub error: Option<String>,
}

#[derive(Default)]
struct Desk {
    /// Pages that have just opened their stream.
    joiners: Vec<Joiner>,
    streams: usize,
    /// Somebody is waiting for a reading.
    asked: bool,
    /// Something was changed that decides when to wake.
    changed: bool,
    stop: bool,
    /// The last reading, and which it is. It is only current while somebody is
    /// watching.
    latest: Option<Arc<Frame>>,
    number: u64,
    current: bool,
}

impl Live {
    pub fn new(
        settings: Settings,
        history: History,
        history_interval: Duration,
        idle_timeout: Duration,
        scanner: Arc<Scanner>,
    ) -> Live {
        Live {
            settings: Mutex::new(settings),
            history: Mutex::new(history),
            history_interval,
            idle_timeout,
            scanner,
            desk: Mutex::default(),
            woken: Condvar::new(),
        }
    }

    /// Whether another page can have a stream.
    pub fn has_room(&self) -> bool {
        let desk = lock(&self.desk);
        desk.streams + desk.joiners.len() < MAX_STREAMS
    }

    /// Takes on a page's stream.
    pub fn join(&self, j: Joiner) {
        lock(&self.desk).joiners.push(j);
        self.woken.notify_all();
    }

    /// The latest reading, or one taken now if nobody was watching. Any number
    /// of requests that come at once share it.
    pub fn frame(&self) -> Option<Arc<Frame>> {
        let mut desk = lock(&self.desk);
        let number = desk.number;
        let current = desk.current;
        desk.asked = true;
        self.woken.notify_all();
        if !current {
            let wait = self.woken.wait_timeout_while(desk, Duration::from_secs(10), |d| d.number == number && !d.stop);
            desk = wait.unwrap_or_else(|e| e.into_inner()).0;
        }
        desk.latest.clone().filter(|_| desk.number != number || current)
    }

    /// Has the thread look at the settings again.
    pub fn changed(&self) {
        lock(&self.desk).changed = true;
        self.woken.notify_all();
    }

    pub fn stop(&self) {
        lock(&self.desk).stop = true;
        self.woken.notify_all();
    }

    pub fn run(&self, roots: Arc<Resolver>, docker_host: &str, parallel: usize) {
        let mut taker = Taker {
            docker: docker::Client::new(docker_host, roots.host_root(), parallel),
            vitals: vitals::Reader::new(roots),
            machine: Machine::default(),
            last: None,
        };
        let mut hub = Hub::default();
        let mut watched = false;
        let mut last_seen: Option<Instant> = None;
        let mut next_poll = Instant::now();
        let mut next_record = Instant::now() + self.history_interval;
        if lock(&self.history).store.is_some() {
            taker.prepare();
        }
        let mut wake_at = Some(Instant::now());
        loop {
            let (joiners, asked, latest) = {
                let mut desk = lock(&self.desk);
                desk.streams = hub.len();
                desk.current = watched && desk.latest.is_some();
                while !(desk.stop || desk.asked || desk.changed) && desk.joiners.is_empty() {
                    desk = match wake_at {
                        None => self.woken.wait(desk).unwrap_or_else(|e| e.into_inner()),
                        Some(at) => match Instant::now() {
                            now if now >= at => break,
                            now => self.woken.wait_timeout(desk, at - now).unwrap_or_else(|e| e.into_inner()).0,
                        },
                    };
                }
                if desk.stop {
                    return;
                }
                desk.changed = false;
                let latest = desk.latest.clone().filter(|_| desk.current);
                (std::mem::take(&mut desk.joiners), std::mem::take(&mut desk.asked), latest)
            };

            let poll = lock(&self.settings).poll;
            let recording = lock(&self.history).store.is_some();
            let json = latest.filter(|_| !joiners.is_empty()).map(|f| encode(&f));
            joiners.into_iter().for_each(|j| hub.join(j, json.as_deref()));
            if asked || hub.len() > 0 {
                last_seen = Some(Instant::now());
            }
            let watched_before = watched;
            watched = last_seen.is_some_and(|t| t.elapsed() < self.idle_timeout);
            if watched && !watched_before {
                self.scanner.watching(true);
                next_poll = Instant::now();
            }
            if !watched && watched_before {
                self.scanner.watching(false);
                if !recording {
                    taker.rest();
                }
                // A page that comes back tomorrow must not be shown what was
                // going on when it left.
                let mut desk = lock(&self.desk);
                (desk.current, desk.latest) = (false, None);
            }

            let now = Instant::now();
            next_poll = next_poll.min(now + poll);
            next_record = next_record.min(now + self.history_interval);
            // While a page is open, its readings are what is recorded.
            let sampled_anyway = watched && poll <= self.history_interval;
            if watched && now >= next_poll || recording && !sampled_anyway && now >= next_record {
                let every = if watched { poll } else { self.history_interval };
                let (sample, report) = taker.take(TOO_OLD.max(every * 3 / 2));
                let frame = Arc::new(Frame { vitals: sample, docker: report, storage: self.scanner.status() });
                if hub.len() > 0 {
                    hub.broadcast(&encode(&frame));
                }
                if recording && Instant::now() + poll / 2 >= next_record {
                    self.record(&frame);
                    next_record = following(next_record, self.history_interval);
                }
                next_poll = following(next_poll, poll);
                let mut desk = lock(&self.desk);
                desk.number += 1;
                desk.current = watched;
                desk.latest = watched.then_some(frame);
                self.woken.notify_all();
            }

            let quiet = last_seen.filter(|_| watched && hub.len() == 0).map(|t| t + self.idle_timeout);
            let refresh = if watched { None } else { self.scanner.tend().map(|d| Instant::now() + d) };
            let poll_at = watched.then_some(next_poll);
            let record_at = (recording && !sampled_anyway).then_some(next_record);
            wake_at = [hub.tend(), quiet, refresh, poll_at, record_at].into_iter().flatten().min();
        }
    }

    fn record(&self, frame: &Frame) {
        // Ports are most of what there is to say about a container, and a link
        // into the past would open the present anyway.
        let containers = frame.docker.containers.iter().cloned().map(|c| docker::Container { ports: vec![], ..c });
        #[derive(Serialize)]
        struct Kept<'a> {
            vitals: &'a Sample,
            docker: Report,
        }
        let docker = Report { containers: containers.collect(), error: frame.docker.error.clone(), ..frame.docker };
        let kept = serde_json::to_vec(&Kept { vitals: &frame.vitals, docker }).unwrap_or_default();
        let mut history = lock(&self.history);
        let Some(store) = &mut history.store else { return };
        let v = &frame.vitals;
        match store.add(v.ts as i64, unix_time() as i64, v.cpu.percent, v.memory.percent, &kept) {
            Ok(()) => history.error = None,
            Err(e) => {
                if history.error.is_none() {
                    log!("history: {e}");
                }
                history.error = Some(e.to_string());
            }
        }
    }
}

/// The next time after now that is a whole number of intervals from `at`.
fn following(at: Instant, every: Duration) -> Instant {
    let late = at.elapsed();
    if late < every { at + every } else { Instant::now() + every }
}

fn encode(f: &Frame) -> Vec<u8> {
    serde_json::to_vec(f).unwrap_or_default()
}

/// Everything a reading comes from.
struct Taker {
    vitals: vitals::Reader,
    docker: docker::Client,
    machine: Machine,
    last: Option<Instant>,
}

impl Taker {
    fn prepare(&mut self) {
        self.vitals.prime();
        self.docker.sample(self.machine);
        self.last = Some(Instant::now());
    }

    fn take(&mut self, too_old: Duration) -> (Sample, Report) {
        if self.last.is_none_or(|t| t.elapsed() > too_old) {
            self.prepare();
            thread::sleep(APART);
        }
        let sample = self.vitals.sample();
        // As the kernel counts them: what this process may use of them is often
        // limited, and says nothing about the containers.
        self.machine = Machine { cores: sample.cpu.count, memory: sample.memory.total };
        let report = self.docker.sample(self.machine);
        self.last = Some(Instant::now());
        (sample, report)
    }

    fn rest(&mut self) {
        self.docker.rest();
        self.last = None;
    }
}
