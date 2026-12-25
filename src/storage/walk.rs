//! Sizes one folder and everything in it.
//!
//! The walk goes depth first, so all it holds is the folders above the one it
//! is in, each open and with the ones in it still to do. Only the folders near
//! the top are remembered one by one; what is deeper is counted into the
//! nearest one that is. With the index of the last walk it only reads the
//! folders that have changed since; see index.rs.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hash::{BuildHasherDefault, Hasher};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::dir::{Dir, Reader, keeps_ctime, name_key};
use super::index::{Head, Kid, Record, Store, Stream, Writer};
use super::pace::Pace;
use super::{Stop, below, join, parent};
use crate::roots;

/// What the platform says about one entry of a folder.
#[derive(Clone, Copy, Debug)]
pub struct Meta {
    pub dir: bool,
    pub file: bool,
    /// The filesystem it is on. A walk never crosses into another, since each
    /// root is sized by itself and would be counted twice.
    pub dev: u64,
    pub ino: u64,
    /// How many names a file has. With more than one it is only counted once.
    pub links: u32,
    /// Bytes it takes up on the disk.
    pub size: u64,
    /// How long it says it is, holes included.
    pub len: u64,
    /// Unix nanoseconds.
    pub ctime: i64,
    pub mtime: i64,
}

/// What reading a folder comes across.
pub enum Seen<'a> {
    /// A regular file, by its inode. Answering true saves looking at it.
    #[cfg_attr(windows, allow(dead_code))]
    Listed(u64),
    Entry(&'a [u8], &'a Meta),
}

/// One folder of a finished walk.
#[derive(Debug, Default, PartialEq)]
pub struct Node {
    pub name: String,
    /// Which of the nodes it is in. The first one is the walked folder.
    pub parent: usize,
    pub size: u64,
    /// Folders in here that could not be entered, so were not counted.
    pub unreadable: u32,
    /// How many folders there are in it, itself included.
    pub dirs: u32,
}

pub enum Failure {
    Stopped,
    /// The folder is gone, or not one any more.
    Gone,
}

impl From<Stop> for Failure {
    fn from(_: Stop) -> Failure {
        Failure::Stopped
    }
}

/// ext4 with small inodes keeps whole seconds, so a change made in the second
/// a folder was read in can leave its ctime as it was. A record made that soon
/// after its folder changed is not relied on.
pub const RACY: Duration = Duration::from_secs(2);

/// Files written this recently, or this large, are the ones likely to be
/// written to again: logs, databases, disk images, downloads.
const HOT_AGE: Duration = Duration::from_secs(48 * 3600);
const HOT_SIZE: u64 = 64 << 20;
/// The same for one that is mostly holes, like a new disk image.
const HOT_LEN: u64 = 1 << 30;
/// Past this many in one folder, reading it in full costs about the same.
const HOT_PER_DIR: usize = 32;

/// How much may be counted twice before a walk is done over in full: one part
/// in this many of the whole, or this many bytes. It adds up from walk to
/// walk, since the next one goes by what this one found.
pub const DOUBT: u64 = 200;
const DOUBT_BYTES: u64 = 1 << 30;

pub struct Walk<'a> {
    /// How many levels below the walked folder are remembered one by one.
    pub depth: usize,
    /// Folders to leave out, as cache keys.
    pub excluded: &'a [String],
    /// Bytes counted so far.
    pub progress: &'a AtomicU64,
    pub pace: Pace<'a>,
    /// RACY and DOUBT, other than in tests.
    pub racy: Duration,
    pub doubt: u64,
    /// None when there is nowhere to keep an index.
    pub index: Option<&'a mut Store>,
    /// Told about an index that could not be written, which only means that
    /// the next walk reads everything.
    pub warn: &'a dyn Fn(&io::Error),
}

impl Walk<'_> {
    /// Sizes the folder at `path`, which must have no links in it. With `full`
    /// nothing is taken from the last walk, nor will be by the next one of a
    /// folder it is in: this may have found what that could not see.
    pub fn run(&mut self, path: &Path, full: bool) -> Result<Vec<Node>, Failure> {
        let (nodes, doubtful) = self.pass(path, full)?;
        if let (true, Some(store)) = (full, self.index.as_deref_mut()) {
            store.forget_above(&roots::key(&path.to_string_lossy()));
        }
        if !doubtful {
            return Ok(nodes);
        }
        self.progress.store(0, Relaxed);
        Ok(self.pass(path, true)?.0)
    }

    fn pass(&mut self, path: &Path, full: bool) -> Result<(Vec<Node>, bool), Failure> {
        let key = roots::key(&path.to_string_lossy());
        let root = Dir::open(path).map_err(|_| Failure::Gone)?;
        let meta = root.meta().map_err(|_| Failure::Gone)?;
        let now = unix_nanos();
        let ordinary = keeps_ctime(&root);
        let store = self.index.as_deref_mut().filter(|_| ordinary);
        let old = store.as_ref().filter(|_| !full).and_then(|s| s.open(&key, meta.dev, now));
        let (full_at, before) = old.as_ref().map_or((now, 0), |o| (o.head.full_at, o.head.doubt));
        let head = Head { key: key.clone(), dev: meta.dev, full_at, pass_at: now, doubt: before };
        let new = store.map(|s| s.create(head, now));
        let mut pass = Pass {
            dev: meta.dev,
            racy_after: now - self.racy.as_nanos() as i64,
            hot_after: now - HOT_AGE.as_nanos() as i64,
            links: Links::new(old.as_ref().map(|o| o.head.pass_at - self.racy.as_nanos() as i64), ordinary),
            old,
            new,
            reused: 0,
            looked_back: false,
            key: key.clone(),
            started: now,
            path: key.clone(),
            excluded: self.excluded.iter().filter(|e| **e != key && below(&key, e)).cloned().collect(),
            rd: Reader::new(),
            was: Record::default(),
            now: Record::default(),
            spare: Vec::new(),
            nodes: vec![Node { name: base_name(path), ..Node::default() }],
        };
        let known = pass.old.as_mut().is_some_and(|o| o.next(&mut pass.was));
        let top = Place { node: 0, depth: 0, own: true };
        let mut stack = Vec::new();
        stack.extend(pass.folder(At::Top(path), meta.ctime, known, top, self)?);
        while let Some(frame) = stack.last_mut() {
            let Some(&kid) = frame.record.kids.get(frame.next) else {
                let done = stack.pop().unwrap();
                pass.leave(done);
                continue;
            };
            frame.next += 1;
            let known = pass.line_up(frame, kid.ino);
            let name = frame.record.name(kid.name);
            pass.path.truncate(frame.path);
            let place = pass.arrive(frame.place, name, self.depth);
            let next = pass.folder(At::In(&frame.dir, name), kid.ctime, known, place, self)?;
            stack.extend(next);
        }
        total(&mut pass.nodes);
        let most = (pass.nodes[0].size / self.doubt).min(DOUBT_BYTES);
        if pass.doubt(before) > most {
            pass.look_back(self)?;
        }
        let doubt = pass.doubt(before);
        let doubtful = doubt > most;
        let Pass { nodes, new, .. } = pass;
        if let (Some(mut new), Some(store)) = (new, self.index.as_deref_mut()) {
            new.head.doubt = doubt;
            if doubtful {
                store.forget(&key);
            } else if let Err(e) = store.keep(new) {
                (self.warn)(&e);
                if full {
                    store.forget(&key); // it is from before what this found
                }
            }
        }
        Ok((nodes, doubtful))
    }
}

/// Parents come before what is in them, so going backwards every node is
/// complete by the time it is added to the one it is in.
fn total(nodes: &mut [Node]) {
    for i in (1..nodes.len()).rev() {
        let Node { parent, size, unreadable, dirs, .. } = nodes[i];
        let p = &mut nodes[parent];
        p.size += size;
        p.unreadable += unreadable;
        p.dirs += dirs;
    }
}

/// Where a folder is in the result.
#[derive(Clone, Copy)]
struct Place {
    /// The node it is counted into: its own, or the nearest above that has one.
    node: usize,
    depth: usize,
    own: bool,
}

/// How to get at a folder.
#[derive(Clone, Copy)]
enum At<'a> {
    Top(&'a Path),
    In(&'a Dir, &'a [u8]),
}

impl At<'_> {
    /// Only for looking at things in it by name, it takes less to open.
    fn open(self, rd: &mut Reader, by_name: bool) -> io::Result<Dir> {
        match self {
            At::Top(path) => Dir::open(path),
            At::In(dir, name) if by_name => rd.open_path(dir, name),
            At::In(dir, name) => rd.open(dir, name),
        }
    }
}

/// A folder whose folders are being walked.
struct Frame {
    dir: Dir,
    record: Record,
    /// The next of the record's kids.
    next: usize,
    /// The inodes of the folders the last walk found in it. Their records are
    /// what comes next in its index.
    old: Vec<u64>,
    old_next: usize,
    place: Place,
    /// How much of the path is this folder's.
    path: usize,
}

/// One time through a folder.
struct Pass {
    dev: u64,
    racy_after: i64,
    hot_after: i64,
    links: Links,
    old: Option<Stream>,
    new: Option<Writer>,
    /// Bytes taken from the last walk without looking at the files again.
    reused: u64,
    looked_back: bool,
    /// The folder the walk started at, as a cache key, and when.
    key: String,
    started: i64,
    /// The folder being walked, as a cache key. Only kept while there are
    /// folders to leave out.
    path: String,
    excluded: Vec<String>,
    rd: Reader,
    /// What the last walk knew of the folder, and what this one does.
    was: Record,
    now: Record,
    /// The buffers of folders that are done, to use again.
    spare: Vec<(Record, Vec<u64>)>,
    nodes: Vec<Node>,
}

impl Pass {
    /// Brings the last walk's index to the folder with this inode, passing
    /// over the ones before it, which are gone. Both list them in the same
    /// order. False when it was not there.
    fn line_up(&mut self, frame: &mut Frame, ino: u64) -> bool {
        let Some(old) = &mut self.old else { return false };
        while let Some(&next) = frame.old.get(frame.old_next).filter(|n| **n <= ino) {
            frame.old_next += 1;
            if next == ino {
                return old.next(&mut self.was);
            }
            old.skip(&mut self.was);
        }
        false
    }

    fn leave(&mut self, frame: Frame) {
        self.skip(frame.old.len() - frame.old_next);
        self.spare.push((frame.record, frame.old));
    }

    fn skip(&mut self, folders: usize) {
        if let Some(old) = &mut self.old {
            (0..folders).for_each(|_| old.skip(&mut self.was));
        }
    }

    /// Where a folder in the one at `parent` goes in the result.
    fn arrive(&mut self, parent: Place, name: &[u8], max_depth: usize) -> Place {
        let depth = parent.depth + 1;
        let own = parent.own && depth <= max_depth;
        let lossy = if own || !self.excluded.is_empty() { String::from_utf8_lossy(name) } else { "".into() };
        if !self.excluded.is_empty() {
            self.path = join(&self.path, &name_key(&lossy));
        }
        if own {
            self.nodes.push(Node { name: lossy.into_owned(), parent: parent.node, ..Node::default() });
        }
        Place { node: if own { self.nodes.len() - 1 } else { parent.node }, depth, own }
    }

    /// Counts one folder's files and finds the folders in it, which are
    /// returned to be walked if there are any. With `known`, `was` is what the
    /// last walk made of it.
    fn folder(&mut self, at: At, ctime: i64, known: bool, place: Place, w: &mut Walk) -> Result<Option<Frame>, Stop> {
        w.pace.step()?;
        if self.links.crowded() {
            self.look_back(w)?;
        }
        let (record, mut old) = self.spare.pop().unwrap_or_default();
        old.clear();
        if known {
            old.extend(self.was.kids.iter().map(|k| k.ino));
        }
        let same = known && self.was.ctime == ctime && !self.was.look_again;
        let found = match if same { self.reuse(at, w)? } else { None } {
            Some(found) => found,
            None => self.read(at, ctime, w)?,
        };
        self.now.look_again |= found.unreadable || ctime > self.racy_after;
        if let Some(new) = &mut self.new {
            new.record(&self.now);
        }
        w.progress.fetch_add(found.size, Relaxed);
        let node = &mut self.nodes[place.node];
        node.size += found.size;
        node.dirs += 1;
        node.unreadable += u32::from(found.unreadable);
        match found.dir {
            Some(dir) if !self.now.kids.is_empty() => {
                let record = std::mem::replace(&mut self.now, record);
                Ok(Some(Frame { dir, record, next: 0, old, old_next: 0, place, path: self.path.len() }))
            }
            _ => {
                self.skip(old.len());
                self.spare.push((record, old));
                Ok(None)
            }
        }
    }

    /// How much may have been counted twice, `before` this walk or in it. One
    /// of the two times is always in a folder that was not read.
    fn doubt(&self, before: u64) -> u64 {
        (before + self.links.doubt()).min(self.reused)
    }

    /// Goes through the last walk's index once more for the files it knew more
    /// than one name of. Those are not in doubt, however many names they gain
    /// or lose: wherever they are, it is not as a file with a single name. In a
    /// row of backups that is nearly all of them, every night.
    fn look_back(&mut self, w: &mut Walk) -> Result<(), Stop> {
        if std::mem::replace(&mut self.looked_back, true) {
            return Ok(());
        }
        let last = w.index.as_deref().and_then(|s| s.open(&self.key, self.dev, self.started));
        let (Some(mut last), mut r) = (last, Record::default()) else { return Ok(()) };
        while last.next(&mut r) {
            w.pace.step()?;
            r.links.iter().for_each(|(ino, _)| self.links.known_before(*ino));
        }
        self.links.settle();
        Ok(())
    }

    /// Takes a folder that has not changed from its record. Its files are not
    /// looked at, other than the ones that may be growing, and without any of
    /// those nor folders in it, it is not even opened. None when it is not
    /// what the record describes after all.
    fn reuse(&mut self, at: At, w: &mut Walk) -> Result<Option<Found>, Stop> {
        std::mem::swap(&mut self.was, &mut self.now);
        let now = &mut self.now;
        let mut dir = None;
        if !now.hot.is_empty() || !now.kids.is_empty() {
            let Ok(d) = at.open(&mut self.rd, true) else { return Ok(None) };
            let mut kept = 0;
            for i in 0..now.hot.len() {
                w.pace.step()?;
                let (name, size) = now.hot[i];
                // With a second name it is counted wherever the walk meets it
                // first, which takes a full read to work out.
                let m = match self.rd.stat(&d, now.name(name)) {
                    Ok(m) if m.file && m.links == 1 => m,
                    _ => return Ok(None),
                };
                now.size = now.size.saturating_sub(size) + m.size;
                if is_hot(&m, self.hot_after) {
                    now.hot[kept] = (name, m.size);
                    kept += 1;
                }
            }
            now.hot.truncate(kept);

            let (mut kept, mut in_order) = (0, true);
            let some_out = some_excluded(&self.excluded, &self.path);
            for i in 0..now.kids.len() {
                w.pace.step()?;
                let kid = now.kids[i];
                let m = match self.rd.stat(&d, now.name(kid.name)) {
                    Ok(m) if m.dir => m,
                    _ => return Ok(None),
                };
                if m.dev != self.dev || some_out && is_excluded(&self.excluded, &self.path, now.name(kid.name)) {
                    now.look_again = true;
                    continue;
                }
                // Another inode is something mounted over it.
                in_order &= m.ino == kid.ino;
                now.kids[kept] = Kid { ino: m.ino, ctime: m.ctime, ..kid };
                kept += 1;
            }
            now.kids.truncate(kept);
            if !in_order {
                now.kids.sort_by_key(|k| k.ino);
            }
            dir = Some(d);
        }
        self.reused += now.size;
        let linked: u64 = now.links.iter().filter(|(ino, _)| self.links.first_known(*ino)).map(|(_, size)| size).sum();
        Ok(Some(Found { size: now.size + linked, dir, unreadable: false }))
    }

    fn read(&mut self, at: At, ctime: i64, w: &mut Walk) -> Result<Found, Stop> {
        let Pass { rd, now, links, dev, hot_after, excluded, path, .. } = self;
        now.clear();
        now.ctime = ctime;
        // Left out silently it would be missing from the totals; counted, the
        // page can say they are incomplete.
        let unreadable = Found { size: 0, dir: None, unreadable: true };
        let Ok(dir) = at.open(rd, false) else { return Ok(unreadable) };
        let some_out = some_excluded(excluded, path);
        let mut linked = 0;
        let read = rd.read(&dir, |seen| {
            let (name, m) = match seen {
                Seen::Entry(name, m) => (name, m),
                Seen::Listed(ino) => {
                    let Some((size, hot)) = links.again(ino) else { return Ok(false) };
                    now.links.push((ino, size));
                    now.look_again |= hot;
                    return w.pace.step().map(|()| true);
                }
            };
            w.pace.step()?;
            if m.dir {
                if m.dev != *dev || some_out && is_excluded(excluded, path, name) {
                    // It may be back with nothing to show for it here.
                    now.look_again = true;
                    return Ok(true);
                }
                let name = now.add_name(name);
                now.kids.push(Kid { ino: m.ino, name, ctime: m.ctime });
            } else if m.links > 1 {
                let hot = is_hot(m, *hot_after);
                now.links.push((m.ino, m.size));
                now.look_again |= hot;
                linked += if links.first(m, hot) { m.size } else { 0 };
            } else {
                now.size += m.size;
                if is_hot(m, *hot_after) && !now.look_again {
                    if now.hot.len() == HOT_PER_DIR {
                        now.look_again = true;
                    } else {
                        let name = now.add_name(name);
                        now.hot.push((name, m.size));
                    }
                }
            }
            Ok(true)
        });
        let Ok(whole) = read else { return Ok(unreadable) };
        let whole = whole?;
        if now.look_again {
            now.hot.clear();
        }
        now.kids.sort_unstable_by_key(|k| k.ino);
        // What could be read of it is counted.
        Ok(Found { size: now.size + linked, dir: Some(dir), unreadable: !whole })
    }
}

/// What came of one folder.
struct Found {
    size: u64,
    dir: Option<Dir>,
    unreadable: bool,
}

fn is_hot(m: &Meta, after: i64) -> bool {
    m.mtime > after || m.size >= HOT_SIZE || m.len >= HOT_LEN
}

fn some_excluded(excluded: &[String], path: &str) -> bool {
    excluded.iter().any(|e| parent(e) == Some(path))
}

fn is_excluded(excluded: &[String], path: &str, name: &[u8]) -> bool {
    let key = join(path, &name_key(&String::from_utf8_lossy(name)));
    excluded.contains(&key)
}

/// Which hard-linked files have been counted. A disk can have millions of
/// them, in a store of packages or a row of backups, so what is kept of each is
/// next to nothing.
struct Links {
    /// How many names of each file have turned up, sixteen inodes together:
    /// files made together have inodes next to each other. The top bit is for
    /// the ones the last walk knew more than one name of.
    met: HashMap<u64, [u8; 16], BuildHasherDefault<InodeHasher>>,
    /// Files changed after this may have been given another name since the last
    /// walk. None when everything is read.
    since: Option<i64>,
    /// Those files, with how many names they have and their size. A name in a
    /// folder that has not changed was counted with it, as the only one, back
    /// when it was.
    asked: HashMap<u64, (u32, u64)>,
    /// The size of the ones there was no room for in there.
    unasked: u64,
    /// Some of the files with more names to come.
    known: HashMap<u64, Known, BuildHasherDefault<InodeHasher>>,
    /// Whether a folder lists files by the inodes they have.
    ordinary: bool,
}

/// What there is to know of a file when another name of it turns up.
struct Known {
    names_left: u32,
    /// In UNITs, with the top bit for a hot one.
    size: u32,
}

const UNIT: u64 = 512;
const HOT: u32 = 1 << 31;
const MET: u8 = 0x7f;
const MOST_ASKED: usize = if cfg!(test) { 500 } else { 50_000 };
const MOST_KNOWN: usize = 100_000;

impl Links {
    fn new(since: Option<i64>, ordinary: bool) -> Links {
        Links { met: HashMap::default(), since, asked: HashMap::new(), unasked: 0, known: HashMap::default(), ordinary }
    }

    /// Whether this is the first name of the file, so the one to count.
    fn first(&mut self, m: &Meta, hot: bool) -> bool {
        if self.since.is_some_and(|since| m.ctime > since) && self.met(m.ino) <= MET {
            if self.asked.len() < MOST_ASKED {
                self.asked.insert(m.ino, (m.links, m.size));
            } else {
                self.unasked += m.size;
            }
        }
        let first = self.first_known(m.ino);
        let size = u32::try_from(m.size / UNIT).ok().filter(|s| s & HOT == 0);
        if let Some(size) = size.filter(|_| first && self.ordinary && self.known.len() < MOST_KNOWN) {
            self.known.insert(m.ino, Known { names_left: m.links - 1, size: if hot { size | HOT } else { size } });
        }
        first
    }

    /// The same for a file the index has as one of several names.
    fn first_known(&mut self, ino: u64) -> bool {
        let n = &mut self.met.entry(ino / 16).or_default()[(ino % 16) as usize];
        *n += u8::from(*n & MET < MET);
        *n & MET == 1
    }

    fn met(&self, ino: u64) -> u8 {
        self.met.get(&(ino / 16)).map_or(0, |n| n[(ino % 16) as usize])
    }

    fn known_before(&mut self, ino: u64) {
        self.met.entry(ino / 16).or_default()[(ino % 16) as usize] |= !MET;
    }

    /// Takes the ones known before off the list.
    fn settle(&mut self) {
        let mut asked = std::mem::take(&mut self.asked);
        asked.retain(|ino, _| self.met(*ino) <= MET);
        self.asked = asked;
    }

    /// Whether there will soon be no room for more to ask about.
    fn crowded(&self) -> bool {
        self.asked.len() > MOST_ASKED / 2
    }

    /// The size of a file and whether it is hot, when it has been looked at
    /// under another name: there is no need to do it again.
    fn again(&mut self, ino: u64) -> Option<(u64, bool)> {
        let Entry::Occupied(mut e) = self.known.entry(ino) else { return None };
        let size = e.get().size;
        e.get_mut().names_left -= 1;
        if e.get().names_left == 0 {
            e.remove();
        }
        self.first_known(ino);
        Some((u64::from(size & !HOT) * UNIT, size & HOT != 0))
    }

    /// How much may have been counted twice: the files that have gained a name
    /// and have others that did not turn up. One may be in a folder that was
    /// not read, or it may be outside the walk.
    fn doubt(&self) -> u64 {
        let short = |ino: u64, links: u32| u32::from(self.met(ino) & MET) < links.min(MET.into());
        let asked = self.asked.iter().filter(|(ino, (links, _))| short(**ino, *links));
        asked.map(|(_, (_, size))| size).sum::<u64>() + self.unasked
    }
}

/// Inode numbers are spread well enough by one multiplication.
#[derive(Default)]
struct InodeHasher(u64);

impl Hasher for InodeHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!("only inodes are hashed")
    }
    fn write_u64(&mut self, n: u64) {
        let n = n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = n ^ n >> 32;
    }
}

pub fn unix_nanos() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as i64
}

fn base_name(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(ino: u64, links: u32, ctime: i64) -> Meta {
        Meta { dir: false, file: true, dev: 1, ino, links, size: 1024, len: 1024, ctime, mtime: 0 }
    }

    #[test]
    fn a_file_is_counted_at_its_first_name_only() {
        let mut l = Links::new(None, true);
        for ino in [1, 15, 16, 17, 1 << 40] {
            assert!(l.first(&file(ino, 3, 0), ino == 16));
            assert_eq!(l.again(ino), Some((1024, ino == 16)));
            assert!(!l.first(&file(ino, 3, 0), false), "looked at all the same");
        }
        assert_eq!(l.again(1), Some((1024, false)));
        assert_eq!(l.again(1), None, "no more names were to come");
        assert_eq!(l.doubt(), 0);

        let mut l = Links::new(None, false);
        assert!(l.first(&file(1, 2, 0), false));
        assert_eq!(l.again(1), None, "the listing may not mean the same file");
    }

    #[test]
    fn a_new_name_is_doubtful_until_every_other_turns_up() {
        let mut l = Links::new(Some(100), true);
        assert!(l.first(&file(1, 2, 50), false));
        assert_eq!(l.doubt(), 0, "nothing new about it");
        assert!(l.first(&file(2, 3, 101), false));
        assert!(!l.first_known(2));
        assert_eq!(l.doubt(), 1024);
        assert!(l.again(2).is_some());
        assert_eq!(l.doubt(), 0);

        // More names than are counted.
        assert!(l.first(&file(3, 1000, 101), false));
        (0..300).for_each(|_| assert!(!l.first_known(3)));
        assert_eq!(l.doubt(), 0);

        // One of several the last time cannot be anywhere as the only one.
        assert!(l.first(&file(4, 3, 101), false) && l.first(&file(5, 3, 101), false));
        assert_eq!(l.doubt(), 2048);
        l.known_before(5);
        l.known_before(6);
        l.settle();
        assert_eq!(l.doubt(), 1024);
        assert!(l.first(&file(6, 3, 101), false) && !l.first_known(6));
        assert_eq!(l.doubt(), 1024);
    }
}
