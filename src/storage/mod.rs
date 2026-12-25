//! A map of what takes up the disk, one folder at a time.
//!
//! Opening a folder reads that one folder live, and takes the size of each
//! folder in it from a small cache. One the cache does not have, or has not
//! had measured for KANSHI_STORAGE_INTERVAL, is walked by a thread of its own;
//! every folder the walk passes near its top is cached too, so looking further
//! in is usually instant. Nothing is walked at startup or for a page nobody
//! has open, and the cache outlives restarts.
//!
//! Sizes are what files take up on the disk, so they match `du` rather than
//! how long files say they are, and a file with several names counts once.

mod cache;
mod codec;
#[cfg_attr(target_os = "linux", path = "dir_linux.rs")]
#[cfg_attr(windows, path = "dir_windows.rs")]
mod dir;
mod index;
mod pace;
mod queue;
#[cfg(test)]
mod tests;
mod walk;

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

use serde::Serialize;

use crate::config::{Config, Settings};
use crate::log;
use crate::roots::{self, Resolver};
use crate::sys::{self, lock};
use crate::vitals::{round1, unix_time};
use cache::{Cache, Sized};
use dir::{Dir, Reader, SEPARATOR, name_key};
use pace::{Cancel, Meter, Pace, Share};
use queue::{Job, Kind, Queue};
use walk::{Meta, Node, Seen, Walk};

/// A walk was told to end.
#[derive(Debug)]
pub struct Stop;

/* ── what the page is sent ──────────────────────────────────────────────── */

/// The part that moves while folders are measured. It is in every live frame,
/// so the page only asks for anything again when `updated_at` changes.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Status {
    pub scanning: bool,
    /// The folder being walked, as the host knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    /// How many wait behind it.
    pub queued: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    /// When the last walk finished.
    pub updated_at: Option<f64>,
    pub error: Option<String>,
}

/// How far the walk has come, going by what the folder came to the last time.
/// The first walk of a folder has nothing to go by.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Progress {
    pub percent: f64,
    pub bytes_done: u64,
    pub bytes_total: u64,
}

#[derive(Debug, Serialize)]
pub struct Snapshot {
    #[serde(flatten)]
    pub status: Status,
    pub roots: Vec<Root>,
    /// What root names are written with, so the page can split a pasted path.
    pub sep: char,
}

#[derive(Debug, Serialize)]
pub struct Root {
    pub name: String,
    pub root: String,
    /// Null until everything in it has been measured.
    pub size: Option<u64>,
    pub unreadable: u32,
    #[serde(flatten)]
    pub prev: Earlier,
}

/// The size an earlier measurement found, and when, if there was one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Earlier {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev_at: Option<i64>,
}

impl From<Option<(u64, i64)>> for Earlier {
    fn from(p: Option<(u64, i64)>) -> Earlier {
        Earlier { prev: p.map(|(size, _)| size as i64), prev_at: p.map(|(_, at)| at) }
    }
}

/// One folder: the folders in it, its largest files, and totals for the files
/// that were counted but not named, so the parts add up to `size` once nothing
/// is pending.
#[derive(Debug, Default, Serialize)]
pub struct Listing {
    /// What was found, relative to the root, with "/" between names on every
    /// platform. When what was asked for is gone it is the deepest folder on
    /// the way there that is not, and `partial` is set.
    pub path: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
    pub size: u64,
    pub dirs: Vec<DirEntry>,
    pub files: Vec<FileEntry>,
    /// Of all the files directly in it, named or not.
    pub file_count: u64,
    pub file_bytes: u64,
    /// Folders that have no size yet.
    pub pending: u32,
    /// Folders in here that could not be entered, so were not counted.
    pub unreadable: u32,
    /// When the oldest size shown was measured.
    pub sized_at: Option<i64>,
    /// The size less what the folders in it have grown by.
    #[serde(flatten)]
    pub prev: Earlier,
}

#[derive(Debug, Serialize)]
pub struct DirEntry {
    pub name: String,
    pub size: u64,
    /// Waiting to be measured.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    #[serde(flatten)]
    pub prev: Earlier,
}

#[derive(Debug, Serialize)]
pub struct FileEntry {
    pub name: String,
    pub size: u64,
}

/// How many files a listing names.
const TOP_FILES: usize = 32;

/* ── the scanner ────────────────────────────────────────────────────────── */

pub struct Scanner {
    roots: Arc<Resolver>,
    interval: Duration,
    min_rescan: Duration,
    tree_depth: usize,
    /// None when there is no cache file for an index to go beside.
    index: Mutex<Option<index::Store>>,
    index_failed: AtomicBool,
    /// Folders to be read in full by the next walk that comes to them, or to
    /// one they are in.
    suspect: Mutex<Vec<String>>,

    /// Percent of a core.
    cpu: AtomicU32,
    excluded: Mutex<Vec<String>>,
    refresh: AtomicBool,

    /// Never locked while the queue is.
    cache: Mutex<Cache>,
    state: Mutex<State>,
    /// Changes with every folder walked, far more often than anything else.
    done: AtomicU64,
}

#[derive(Default)]
struct State {
    queue: Queue,
    /// What the folder being walked came to last time.
    total: u64,
    updated_at: Option<f64>,
    error: Option<String>,
    /// There is a thread walking.
    walking: bool,
    /// Nobody has the dashboard open.
    idle: bool,
    /// When to look for folders to refresh next, in unix seconds.
    due: i64,
    closed: bool,
}

/// A configured root that is there right now.
struct RootDir {
    label: String,
    /// As configured.
    path: String,
    /// With links resolved, since a walk never follows any.
    real: PathBuf,
}

impl RootDir {
    fn key(&self) -> String {
        roots::key(&self.real.to_string_lossy())
    }
}

impl Scanner {
    pub fn new(cfg: &Config, roots: Arc<Resolver>) -> Scanner {
        let mut index = None;
        let cache = cfg
            .storage_cache
            .as_ref()
            .map(|path| Cache::open(path.clone()).inspect(|_| index = Some(index::Store::new(path))));
        let cache = match cache {
            Some(Err(e)) => {
                let path = cfg.storage_cache.as_deref().unwrap_or(Path::new("")).display();
                log!("storage cache {path}: {e} — folder sizes will not survive a restart");
                Cache::default()
            }
            Some(Ok(mut c)) => {
                c.rest();
                c
            }
            None => Cache::default(),
        };
        let s = Scanner {
            roots,
            interval: cfg.storage_interval,
            min_rescan: cfg.storage_min_rescan,
            tree_depth: cfg.tree_depth,
            index: Mutex::new(index),
            index_failed: AtomicBool::new(false),
            suspect: Mutex::default(),
            cpu: AtomicU32::new(100),
            excluded: Mutex::default(),
            refresh: AtomicBool::new(false),
            cache: Mutex::new(cache),
            state: Mutex::new(State { idle: true, ..State::default() }),
            done: AtomicU64::new(0),
        };
        *lock(&s.excluded) = s.excluded_keys(&cfg.settings.storage_exclude);
        s.set_pace(&cfg.settings);
        s
    }

    fn set_pace(&self, settings: &Settings) {
        self.cpu.store(settings.storage_cpu.round() as u32, Relaxed);
        self.refresh.store(settings.storage_refresh, Relaxed);
    }

    /// Takes over settings changed from the dashboard.
    pub fn configure(&self, settings: &Settings) {
        self.set_pace(settings);
        let mut s = lock(&self.state);
        s.due = 0;
        if !settings.storage_refresh {
            s.queue.drop_all(Kind::Background);
        }
        drop(s);
        let new = self.excluded_keys(&settings.storage_exclude);
        let old = std::mem::replace(&mut *lock(&self.excluded), new.clone());
        // Every folder above one that is left out from now on, or is not any
        // more, comes to something else.
        let gone = old.iter().filter(|k| !new.contains(k));
        let changed: Vec<&String> = gone.chain(new.iter().filter(|k| !old.contains(k))).collect();
        let mut cache = lock(&self.cache);
        for k in &changed {
            let mut key = Some(&k[..]);
            while let Some(k) = key {
                cache.remove(k);
                key = parent(k);
            }
        }
        // A walk goes by the list it started with.
        lock(&self.state).queue.start_over(&changed);
    }

    /// Folders to leave out, as cache keys. They may be written as host paths
    /// or, in a container, as the paths it sees. A walk never follows a link,
    /// so it only comes to what one leads to under its own name.
    fn excluded_keys(&self, paths: &[String]) -> Vec<String> {
        let keys = paths.iter().map(|p| roots::key(p));
        let mut out: Vec<String> = keys.flat_map(|p| [roots::key(&self.roots.container_path(&p)), p]).collect();
        #[cfg(target_os = "linux")]
        out.extend(paths.iter().map(|p| roots::key(&self.roots.followed(p).to_string_lossy())));
        out.sort();
        out.dedup();
        out
    }

    /// The queue's state, and how far the walk has come.
    pub fn status(&self) -> Status {
        let s = lock(&self.state);
        let current = s.queue.current.as_ref();
        let done = self.done.load(Relaxed);
        Status {
            // What waits for the disk to be less busy waits without a thread.
            scanning: s.walking && (current.is_some() || s.queue.len() > 0),
            current: current.map(|c| c.job.label.clone()),
            queued: s.queue.len(),
            progress: current.filter(|_| s.total > 0).map(|_| Progress {
                percent: round1((done as f64 / s.total as f64 * 100.0).min(100.0)),
                bytes_done: done,
                bytes_total: s.total,
            }),
            updated_at: s.updated_at,
            error: s.error.clone(),
        }
    }

    /// Not the ones that are left out, or in a folder that is.
    fn root_dirs(&self) -> Vec<RootDir> {
        let list = self.roots.roots();
        let excluded = lock(&self.excluded).clone();
        let real = list.iter().map(|r| {
            // Windows would answer with a \\?\ path, and its links are
            // followed by whatever opens them.
            let real = if cfg!(windows) { roots::clean(&r.path) } else { fs::canonicalize(&r.path).ok()? };
            Path::is_dir(&real).then(|| RootDir { label: r.label.clone(), path: r.path.clone(), real })
        });
        // One that is not mounted is no root either.
        real.flatten().filter(|r| !excluded.iter().any(|e| below(e, &r.key()))).collect()
    }

    fn root_keys(&self) -> Vec<String> {
        self.root_dirs().iter().map(RootDir::key).collect()
    }

    pub fn snapshot(&self) -> Snapshot {
        let roots = self.root_dirs().into_iter().map(|r| {
            let s = lock(&self.cache).get(&r.key());
            Root {
                name: r.label,
                root: r.path,
                size: s.map(|s| s.size),
                unreadable: s.map_or(0, |s| s.unreadable),
                prev: s.and_then(|s| s.prev).into(),
            }
        });
        Snapshot { roots: roots.collect(), status: self.status(), sep: SEPARATOR }
    }
}

/* ── listing ────────────────────────────────────────────────────────────── */

/// A folder that has just been read.
#[derive(Default)]
struct Opened {
    path: PathBuf,
    names: Vec<String>,
    partial: bool,
    /// The root itself could not be read.
    locked: bool,
    /// Only a part of it could be read.
    cut_short: bool,
    dev: u64,
    /// The folders in it that a walk would enter, as the disk has them.
    dirs: Vec<Vec<u8>>,
}

impl Scanner {
    /// Finds `rel` ("home/yuuki", or "" for the root itself) by looking each
    /// name up in the folder above it, so it can only name what a walk would
    /// reach: no "..", no links, nothing excluded and no other filesystem. Of
    /// one that is gone it opens the deepest folder on the way that is not.
    ///
    /// Only the folder it ends at is read, and none of its files are kept:
    /// they are shown to `file` as they go by.
    fn open(&self, root: usize, rel: &str, mut file: impl FnMut(&[u8], &Meta)) -> Option<Opened> {
        let excluded = lock(&self.excluded).clone();
        let root = self.root_dirs().into_iter().nth(root)?;
        let mut rd = Reader::new();
        let (mut path, mut names, mut partial) = (root.real, Vec::new(), false);
        let locked = |path| Some(Opened { path, locked: true, ..Opened::default() });
        let Ok(mut dir) = Dir::open(&path) else { return locked(path) };
        let dev = dir.meta().ok()?.dev;

        let enters = |path: &Path, name: &str, on: u64| {
            on == dev && (excluded.is_empty() || !excluded.contains(&roots::key(&path.join(name).to_string_lossy())))
        };
        let mut above = Vec::new();
        for name in rel.split('/').filter(|n| !n.is_empty()) {
            let there = dir.enter(&mut rd, name).filter(|_| name != "." && name != "..");
            let there = there.filter(|(name, d)| d.meta().is_ok_and(|m| enters(&path, name, m.dev)));
            let Some((name, d)) = there else {
                partial = true;
                break;
            };
            path.push(&name);
            names.push(name);
            above.push(std::mem::replace(&mut dir, d));
        }
        loop {
            let mut dirs = Vec::new();
            let read = rd.read(&dir, |seen| {
                let Seen::Entry(name, m) = seen else { return Ok(false) };
                if !m.dir {
                    file(name, m);
                } else if enters(&path, &String::from_utf8_lossy(name), m.dev) {
                    dirs.push(name.to_vec());
                }
                Ok(true)
            });
            if let Ok(whole) = read {
                let cut_short = !whole.unwrap_or(false);
                return Some(Opened { path, names, partial, locked: false, cut_short, dev, dirs });
            }
            // It can be looked up and still refuse to be read.
            let Some(d) = above.pop() else { return locked(path) };
            dir = d;
            names.pop();
            path.pop();
            partial = true;
        }
    }

    /// Reads one folder and sizes the folders in it from the cache, queueing a
    /// walk of each one the cache does not have or has let grow old, or that a
    /// clock gone wrong has dated in the future. None only when there is no
    /// such root.
    pub fn list(self: &Arc<Self>, root: usize, rel: &str) -> Option<Listing> {
        // Files are counted as they go by and only the largest are kept, so a
        // folder of a million takes no more memory than an empty one.
        let mut top: BinaryHeap<Reverse<(u64, Reverse<String>)>> = BinaryHeap::new();
        let mut linked = HashSet::new();
        let (mut file_count, mut file_bytes) = (0, 0);
        let o = self.open(root, rel, |name, m| {
            if m.links > 1 && !linked.insert(m.ino) {
                return;
            }
            file_count += 1;
            file_bytes += m.size;
            if m.size > 0 && (top.len() < TOP_FILES || top.peek().is_some_and(|Reverse((least, _))| m.size > *least)) {
                top.push(Reverse((m.size, Reverse(String::from_utf8_lossy(name).into_owned()))));
                if top.len() > TOP_FILES {
                    top.pop();
                }
            }
        })?;
        let mut out = Listing { path: o.names.join("/"), partial: o.partial, ..Listing::default() };
        if o.locked {
            out.unreadable = 1;
            return Some(out);
        }
        out.unreadable = u32::from(o.cut_short);
        (out.file_count, out.file_bytes, out.size) = (file_count, file_bytes, file_bytes);
        let files = top.into_sorted_vec().into_iter();
        out.files = files.map(|Reverse((size, Reverse(name)))| FileEntry { name, size }).collect();

        let now = unix_time() as i64;
        let key = roots::key(&o.path.to_string_lossy());
        let cached = lock(&self.cache).children(&key);
        let mut present = HashSet::new();
        let mut jobs = Vec::new();
        let mut oldest: Option<i64> = None;
        let (mut grown, mut since, mut dirs) = (0i64, None, 1u32);
        for raw in &o.dirs {
            let name = String::from_utf8_lossy(raw).into_owned();
            let Some(s) = cached.get(&name_key(&name)) else {
                jobs.push(self.job(&o, raw, Kind::Urgent, false));
                present.insert(name_key(&name));
                out.pending += 1;
                out.dirs.push(DirEntry { name, size: 0, pending: true, prev: Earlier::default() });
                continue;
            };
            present.insert(name_key(&name));
            if let Some((size, at)) = s.prev {
                grown += s.size as i64 - size as i64;
                since = Some(since.map_or(at, |t: i64| t.min(at)));
            }
            out.size += s.size;
            out.unreadable += s.unreadable;
            dirs = dirs.saturating_add(s.dirs);
            oldest = Some(oldest.map_or(s.at, |t| t.min(s.at)));
            if !self.interval.is_zero() && (now - s.at > self.interval.as_secs() as i64 || s.at > now) {
                jobs.push(self.job(&o, raw, Kind::Stale, false));
            }
            out.dirs.push(DirEntry { name, size: s.size, pending: false, prev: s.prev.into() });
        }
        out.dirs.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)));
        out.sized_at = oldest;

        let roots = self.root_keys();
        let mut cache = lock(&self.cache);
        if !o.cut_short {
            cache.prune(&key, &present, &roots);
        }
        cache.opened(&key, now);
        if out.pending == 0 {
            // All there, so the folder's own size is as fresh as its oldest
            // part, and the folder above can use it. What it came to before is
            // worked out from its parts as well: the page lists a folder again
            // after each walk, so what was put here last is a mix.
            let prev = since.map(|at| ((out.size as i64 - grown).max(0) as u64, at));
            out.prev = prev.into();
            let (size, unreadable) = (out.size, out.unreadable);
            cache.put(&key, Sized { size, unreadable, dirs, at: oldest.unwrap_or(now), prev });
        }
        drop(cache);
        let (urgent, stale): (Vec<_>, Vec<_>) = jobs.into_iter().partition(|(_, j)| j.kind == Kind::Urgent);
        self.enqueue(urgent);
        self.enqueue(stale);
        Some(out)
    }

    /// Walks every folder in one again, in full, ahead of anything queued. The
    /// ones measured a moment ago are left alone.
    pub fn rescan(self: &Arc<Self>, root: usize, rel: &str) -> Option<Status> {
        let o = self.open(root, rel, |_, _| {})?;
        let key = roots::key(&o.path.to_string_lossy());
        let cached = lock(&self.cache).children(&key);
        let now = unix_time() as i64;
        let recent = now - self.min_rescan.as_secs() as i64;
        let due = o.dirs.iter().filter(|name| {
            let s = cached.get(&name_key(&String::from_utf8_lossy(name)));
            s.is_none_or(|s| s.at <= recent || s.at > now)
        });
        let jobs: Vec<_> = due.map(|name| self.job(&o, name, Kind::Urgent, true)).collect();
        if jobs.is_empty() {
            // Its files have just been read, but no walk will say so to the
            // folders above. The index is in use while there is one, and that
            // can take an hour.
            let mut suspect = lock(&self.suspect);
            suspect.retain(|k| *k != key);
            suspect.push(key);
        }
        self.enqueue(jobs);
        Some(self.status())
    }

    fn job(&self, dir: &Opened, name: &[u8], kind: Kind, full: bool) -> (String, Job) {
        let path = dir.path.join(os_name(name));
        let text = path.to_string_lossy();
        let (key, label) = (roots::key(&text), self.roots.host_path(&text).to_string());
        (key, Job { path, label, dev: dir.dev, kind, full })
    }
}

#[cfg(unix)]
fn os_name(name: &[u8]) -> &std::ffi::OsStr {
    std::os::unix::ffi::OsStrExt::from_bytes(name)
}

#[cfg(windows)]
fn os_name(name: &[u8]) -> String {
    String::from_utf8_lossy(name).into_owned()
}

/* ── walking ────────────────────────────────────────────────────────────── */

/// A queue that takes longer than this is saved along the way, so a power cut
/// costs a minute of walking and not all of it.
const SAVE_EVERY: Duration = Duration::from_secs(60);

/// How often to look again while there is nothing to refresh, or the disk is
/// too busy for it.
const LOOK_AGAIN: i64 = 3600;
const HELD_BACK: i64 = 60;

impl Scanner {
    fn enqueue(self: &Arc<Self>, jobs: Vec<(String, Job)>) {
        if !jobs.is_empty() {
            lock(&self.state).queue.add(jobs);
            self.start();
        }
    }

    /// Has a thread walk what is queued, if there is none yet.
    fn start(self: &Arc<Self>) {
        let mut s = lock(&self.state);
        if s.walking || s.closed || s.queue.len() == 0 {
            return;
        }
        let me = self.clone();
        let started = thread::Builder::new().name("walk".into()).spawn(move || me.walk_all());
        s.walking = started.is_ok(); // or the next listing tries again
    }

    fn walk_all(self: Arc<Self>) {
        // It never goes back to normal: Linux lets nobody raise a priority
        // again, so the thread ends with the queue.
        sys::yield_to_others(false);
        let (mut idle, mut saved, mut meter) = (false, Instant::now(), None);
        while let Some((key, job, cancel)) = self.next(&mut meter) {
            let background = job.kind == Kind::Background;
            if idle != background {
                idle = background;
                sys::yield_to_others(idle);
                meter = None; // the two are not measured alike
            }
            let meter = meter.get_or_insert_with(Meter::new);
            // The panic has been printed. One folder it cannot get through must
            // not be the end of measuring all others.
            let walk = AssertUnwindSafe(|| self.walk_one(&key, &job, &cancel, meter));
            if panic::catch_unwind(walk).is_err() {
                // Nor be tried over and over: it is due again when any other
                // would be, and until then the page says it is incomplete.
                let mut cache = lock(&self.cache);
                let s = cache.get(&key).unwrap_or_default();
                cache.put(&key, Sized { at: unix_time() as i64, unreadable: s.unreadable.max(1), ..s });
                drop(cache);
                lock(&self.state).queue.current = None;
            }
            if saved.elapsed() > SAVE_EVERY {
                self.save();
                saved = Instant::now();
            }
        }
    }

    /// Takes the next folder to walk. When there is none to start now, the
    /// cache is saved and the thread is done.
    fn next(&self, meter: &mut Option<Meter>) -> Option<(String, Job, Arc<Cancel>)> {
        loop {
            let kind = lock(&self.state).queue.next_kind();
            let held = kind == Some(Kind::Background) && dir::disk_busy();
            if kind.is_none() || held {
                self.save();
            }
            let mut s = lock(&self.state);
            if s.closed || s.queue.next_kind().is_none() || held && s.queue.next_kind() == kind {
                if meter.is_some() {
                    // It makes room in memory once more as it goes, and what
                    // two threads ask for at a time could be more than there is.
                    drop(s);
                    *meter = None;
                    continue;
                }
                s.walking = false;
                return None;
            }
            if kind.is_none() {
                continue; // something came while the cache was saved
            }
            self.done.store(0, Relaxed);
            s.total = 0;
            let c = s.queue.next()?;
            let next = (c.key.clone(), c.job.clone(), c.cancel.clone());
            drop(s);
            let total = lock(&self.cache).get(&next.0).map_or(0, |s| s.size);
            lock(&self.state).total = total;
            return Some(next);
        }
    }

    fn walk_one(&self, key: &str, job: &Job, cancel: &Cancel, meter: &mut Meter) {
        let started = unix_time() as i64;
        let excluded = lock(&self.excluded).clone();
        if excluded.iter().any(|e| below(e, key)) {
            lock(&self.state).queue.current = None; // it was not when it was queued
            return;
        }
        let mut index = lock(&self.index);
        for k in std::mem::take(&mut *lock(&self.suspect)) {
            if let Some(store) = &*index {
                store.forget(&k);
                store.forget_above(&k);
            }
        }
        let share = if job.kind == Kind::Background { Share::Background } else { Share::Cpu(&self.cpu) };
        let found = Walk {
            depth: self.tree_depth,
            excluded: &excluded,
            progress: &self.done,
            pace: Pace::new(cancel, share, meter),
            racy: walk::RACY,
            doubt: walk::DOUBT,
            index: index.as_mut(),
            warn: &|e| {
                if !self.index_failed.swap(true, Relaxed) {
                    log!("storage index: {e} — folders will be measured in full each time");
                }
            },
        }
        .run(&job.path, job.full);
        drop(index);
        let nodes = match found {
            Ok(nodes) => Some(nodes),
            Err(walk::Failure::Stopped) => None,
            // Gone, or not a folder any more. Noted down as an empty one that
            // cannot be read, a listing that still shows it does not ask for
            // it again and again.
            Err(walk::Failure::Gone) => Some(vec![Node { unreadable: 1, dirs: 1, ..Node::default() }]),
        };
        // Given up on as it finished, it still is: folders in it may have been
        // queued since, or left out, which is settled with the cache locked.
        let roots = self.root_keys();
        let mut cache = lock(&self.cache);
        let nodes = nodes.filter(|_| !cancel.is_set());
        if let Some(nodes) = &nodes {
            cache.store(key, nodes, started, &roots);
        }
        drop(cache);
        let mut s = lock(&self.state);
        if nodes.is_some() {
            s.updated_at = Some(unix_time());
        }
        s.queue.current = None;
    }

    /// Writes the cache out. A failure goes where the page will show it.
    fn save(&self) {
        let mut cache = lock(&self.cache);
        let error = cache.save().err().map(|e| format!("storage cache: {e}"));
        let mut s = lock(&self.state);
        if s.idle {
            cache.rest();
        }
        s.error = error;
    }

    /// Says whether anyone has the dashboard open.
    ///
    /// When the last one goes, the walks nobody is waiting for are given up. A
    /// folder with no size yet, a rescan somebody asked for and background
    /// walks carry on.
    pub fn watching(&self, watching: bool) {
        let mut s = lock(&self.state);
        s.idle = !watching;
        if !watching {
            // A page opened for ten seconds in the morning would otherwise have
            // every folder on it walked for an empty room.
            s.queue.drop_all(Kind::Stale);
            let walking = s.walking;
            drop(s);
            if !walking {
                self.save();
            }
        }
    }

    /// Keeps the folders opened lately fresh while nobody is watching, if that
    /// is switched on, so that the next visit finds them measured. Returns how
    /// long until there is something to look at again.
    pub fn tend(self: &Arc<Self>) -> Option<Duration> {
        let now = unix_time() as i64;
        if !self.refresh.load(Relaxed) || self.interval.is_zero() {
            return None;
        }
        {
            let s = lock(&self.state);
            if !s.idle || s.closed {
                return None;
            }
            if now < s.due && s.due - now <= LOOK_AGAIN {
                return Some(Duration::from_secs((s.due - now) as u64));
            }
            if s.walking {
                return Some(Duration::from_secs(HELD_BACK as u64));
            }
        }
        let (due, next) = lock(&self.cache).due(now, self.interval);
        let mut wait = next.map_or(LOOK_AGAIN, |at| (at - now).clamp(HELD_BACK, LOOK_AGAIN));
        if !due.is_empty() || lock(&self.state).queue.len() > 0 {
            wait = HELD_BACK;
            if !dir::disk_busy() {
                self.enqueue(self.refreshable(due));
                self.start();
            }
        }
        lock(&self.state).due = now + wait;
        if !lock(&self.state).walking {
            self.save();
        }
        Some(Duration::from_secs(wait as u64))
    }

    /// The folders among these that are still part of the map.
    fn refreshable(&self, keys: Vec<String>) -> Vec<(String, Job)> {
        let roots = self.root_keys();
        let excluded = lock(&self.excluded).clone();
        let wanted = keys.into_iter().filter(|k| {
            roots.iter().any(|r| r != k && below(r, k))
                && !roots.contains(k)
                && !excluded.iter().any(|e| below(e, k))
                && !k.contains(char::REPLACEMENT_CHARACTER) // which is not its name
        });
        let job = |k: String| {
            let label = self.roots.host_path(&k).to_string();
            // One that is gone is found out by its walk.
            let dev = Dir::open(Path::new(&k)).and_then(|d| d.meta()).map_or(0, |m| m.dev);
            (k.clone(), Job { path: k.into(), label, dev, kind: Kind::Background, full: false })
        };
        wanted.map(job).collect()
    }

    /// Stops walking and saves what has been learnt.
    pub fn close(&self) {
        let mut s = lock(&self.state);
        s.closed = true;
        if let Some(c) = &s.queue.current {
            c.cancel.cancel();
        }
        drop(s);
        self.save();
    }
}

/* ── cache keys ─────────────────────────────────────────────────────────── */

/// The key of the folder a folder is in. None for the top of a volume.
fn parent(key: &str) -> Option<&str> {
    let i = key.rfind(SEPARATOR)?;
    let top = i == 0 || cfg!(windows) && i == 2 && key.as_bytes()[1] == b':';
    match (top, i + 1 == key.len()) {
        (_, true) => None,
        (true, _) => Some(&key[..=i]),
        _ => Some(&key[..i]),
    }
}

/// The key of a folder in another one. With no name it is what every key in
/// there starts with.
fn join(dir: &str, name: &str) -> String {
    let sep = if dir.ends_with(SEPARATOR) { "" } else { std::path::MAIN_SEPARATOR_STR };
    [dir, sep, name].concat()
}

/// Whether a folder is `dir` itself or somewhere in it.
fn below(dir: &str, key: &str) -> bool {
    match key.strip_prefix(dir) {
        Some(rest) => rest.is_empty() || dir.ends_with(SEPARATOR) || rest.starts_with(SEPARATOR),
        None => false,
    }
}
