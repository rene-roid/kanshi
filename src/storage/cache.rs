//! What the storage map remembers: the size of every folder a walk has passed
//! near the top of, and which folders were looked at lately.
//!
//! It is one entry per folder, a few thousand for a whole machine, and one
//! file that is written whole when the walks are done. Nobody needs it while
//! nothing is walked or looked at, so then it is only on disk.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;
use std::{fs, io};

use super::codec::{Decode, checksum, put_bytes, put_number};
use super::dir::{SEPARATOR, name_key};
use super::walk::Node;
use super::{below, join};
use crate::config::replace_file;
use crate::vitals::unix_time;

/// Changed whenever the file changes shape. An older one is dropped and built
/// up again.
const MAGIC: &[u8; 8] = b"KANSHIC2";

/// What is known of one folder. Times are unix seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sized {
    pub size: u64,
    pub unreadable: u32,
    /// Folders in it, which is what walking it costs.
    pub dirs: u32,
    pub at: i64,
    /// An earlier size to compare with, and when it was measured.
    pub prev: Option<(u64, i64)>,
}

/// A size measured again sooner than this is not a new one to compare with:
/// pressing Rescan twice would otherwise turn every change into none.
const MIN_BASELINE: i64 = 3600;

impl Sized {
    /// This one, as it replaces an earlier measurement of the same folder.
    fn after(self, old: Sized) -> Sized {
        let prev = if self.at - old.at >= MIN_BASELINE { Some((old.size, old.at)) } else { old.prev };
        Sized { prev, ..self }
    }
}

/// Folders listed longer ago than this are no longer kept fresh.
const OPENED_FOR: i64 = 14 * 86_400;

#[derive(Default)]
struct Data {
    /// By cache key. Everything in a folder is next to it, since no name
    /// contains a separator.
    folders: BTreeMap<String, Sized>,
    /// When each folder was last listed.
    opened: BTreeMap<String, i64>,
}

#[derive(Default)]
pub struct Cache {
    /// None keeps it in memory only.
    path: Option<PathBuf>,
    data: Option<Data>,
    dirty: bool,
    /// The file is there and could not be read, so `data` is only what has
    /// been learnt since.
    unread: bool,
}

impl Cache {
    /// A path that cannot be written to is reported now, not after the first
    /// walk. So is a file that cannot be read, which is left as it is.
    pub fn open(path: PathBuf) -> io::Result<Cache> {
        let mut c = Cache { path: Some(path), ..Cache::default() };
        c.load()?;
        c.dirty = true;
        c.save()?;
        Ok(c)
    }

    /// Reads the file back, if it has to be. Only one that is not there, or
    /// makes no sense, counts as empty.
    fn load(&mut self) -> io::Result<()> {
        if self.data.is_some() && !self.unread {
            return Ok(());
        }
        self.unread = true;
        let raw = match self.path.as_ref().map(fs::read) {
            Some(Err(e)) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            raw => raw.and_then(Result::ok),
        };
        self.unread = false;
        let mut data = raw.and_then(|raw| decode(&raw)).unwrap_or_default();
        let since = self.data.take().unwrap_or_default();
        data.folders.extend(since.folders);
        data.opened.extend(since.opened);
        self.data = Some(data);
        Ok(())
    }

    fn data(&mut self) -> &mut Data {
        let _ = self.load(); // tried again the next time, and before it is saved
        self.data.get_or_insert_default()
    }

    /// Writes the file if anything has changed. If that fails it stays marked
    /// as changed, so the next one tries again.
    pub fn save(&mut self) -> io::Result<()> {
        if self.dirty {
            self.load()?;
        }
        let (Some(path), Some(data), true) = (&self.path, &mut self.data, self.dirty) else { return Ok(()) };
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let now = unix_time() as i64;
        data.opened.retain(|_, at| lately(*at, now));
        replace_file(path, &encode(data))?;
        self.dirty = false;
        Ok(())
    }

    /// Leaves it on disk only, until it is needed again.
    pub fn rest(&mut self) {
        if self.path.is_some() && !self.dirty {
            self.data = None;
        }
    }

    pub fn get(&mut self, key: &str) -> Option<Sized> {
        self.data().folders.get(key).copied()
    }

    pub fn put(&mut self, key: &str, s: Sized) {
        self.data().folders.insert(key.to_string(), s);
        self.dirty = true;
    }

    pub fn remove(&mut self, key: &str) {
        self.dirty |= self.data().folders.remove(key).is_some();
    }

    /// The folders in `dir`, by name.
    pub fn children(&mut self, dir: &str) -> BTreeMap<String, Sized> {
        children(&self.data().folders, dir).map(|(name, s)| (name.to_string(), *s)).collect()
    }

    /// Replaces all that is known of a folder and what is in it with what a
    /// walk found. Entries deeper than the walk remembers are dropped, since
    /// they are older than it is. Other roots in there are left alone: a drive
    /// mounted below / is not part of its walk.
    pub fn store(&mut self, key: &str, nodes: &[Node], at: i64, roots: &[String]) {
        let mut keys: Vec<String> = Vec::with_capacity(nodes.len());
        let mut found = Vec::with_capacity(nodes.len());
        for n in nodes {
            let k = if keys.is_empty() { key.to_string() } else { join(&keys[n.parent], &name_key(&n.name)) };
            let now = Sized { size: n.size, unreadable: n.unreadable, dirs: n.dirs, at, prev: None };
            found.push(match self.data().folders.get(&k) {
                Some(old) => now.after(*old),
                None => now,
            });
            keys.push(k);
        }
        self.remove_tree(key, roots);
        self.data().folders.extend(keys.into_iter().zip(found));
        self.dirty = true;
    }

    /// Forgets the folders in `dir` that are no longer there, so one made
    /// again under the same name starts afresh. A drive mounted there is still
    /// there, though it is not one of the folders a walk would enter.
    pub fn prune(&mut self, dir: &str, present: &HashSet<String>, roots: &[String]) {
        let gone: Vec<String> = children(&self.data().folders, dir)
            .filter(|(name, _)| !present.contains(*name))
            .map(|(name, _)| join(dir, name))
            .filter(|k| !roots.contains(k))
            .collect();
        gone.iter().for_each(|k| self.remove_tree(k, roots));
    }

    fn remove_tree(&mut self, key: &str, roots: &[String]) {
        let folders = &mut self.data().folders;
        let doomed: Vec<String> = folders
            .get_key_value(key)
            .into_iter()
            .chain(inside(folders, key))
            .map(|(k, _)| k.clone())
            .filter(|k| !roots.iter().any(|r| r != key && below(key, r) && below(r, k)))
            .collect();
        doomed.iter().for_each(|k| {
            folders.remove(k);
        });
        self.dirty |= !doomed.is_empty();
    }

    /// Notes that a folder was just listed.
    pub fn opened(&mut self, dir: &str, at: i64) {
        self.data().opened.insert(dir.to_string(), at);
        self.dirty = true;
    }

    /// The folders in the ones listed lately whose size is due to be measured
    /// again, most recently listed first, and when the next one will be.
    pub fn due(&mut self, now: i64, interval: Duration) -> (Vec<String>, Option<i64>) {
        let data = self.data();
        let mut opened: Vec<_> = data.opened.iter().filter(|(_, at)| lately(**at, now)).collect();
        opened.sort_by_key(|(_, at)| -**at);
        let (mut due, mut next) = (Vec::new(), None);
        for (dir, _) in opened {
            for (name, s) in children(&data.folders, dir) {
                let at = s.at + refresh_after(s.dirs, interval);
                if at <= now || s.at > now {
                    due.push(join(dir, name));
                } else {
                    next = Some(next.map_or(at, |n: i64| n.min(at)));
                }
            }
        }
        (due, next)
    }
}

/// Whether a folder listed at `at` is still worth keeping fresh, and so worth
/// remembering.
fn lately(at: i64, now: i64) -> bool {
    (now - at).abs() < OPENED_FOR // the clock may have been ahead
}

/// How old a size may get before it is measured again with nobody looking. A
/// little sooner than a visitor would find it out of date; but a folder with a
/// great many folders in it takes real work even with an index, and once a day
/// is often enough for that.
fn refresh_after(dirs: u32, interval: Duration) -> i64 {
    let soon = interval.as_secs() as i64 * 3 / 4;
    (soon * i64::from(dirs) / 20_000).clamp(soon, soon.max(86_400))
}

/// Every entry in a folder, at any depth.
fn inside<'a>(folders: &'a BTreeMap<String, Sized>, dir: &str) -> impl Iterator<Item = (&'a String, &'a Sized)> {
    let from = join(dir, "");
    folders.range(from.clone()..).take_while(move |(k, _)| k.starts_with(&from))
}

/// The entries directly in a folder, by name.
fn children<'a>(folders: &'a BTreeMap<String, Sized>, dir: &str) -> impl Iterator<Item = (&'a str, &'a Sized)> {
    let skip = join(dir, "").len();
    inside(folders, dir)
        .map(move |(k, s)| (&k[skip..], s))
        .filter(|(name, _)| !name.is_empty() && !name.contains(SEPARATOR))
}

/* ── the file ───────────────────────────────────────────────────────────── */

/// Keys are in order, so each only has to say what differs from the one before.
fn encode(data: &Data) -> Vec<u8> {
    let mut b = Vec::new();
    let mut last = "";
    put_number(&mut b, data.folders.len() as u64);
    for (key, s) in &data.folders {
        put_key(&mut b, last, key);
        for n in [s.size, s.unreadable.into(), s.dirs.into(), s.at as u64] {
            put_number(&mut b, n);
        }
        let (size, at) = s.prev.map_or((0, 0), |(size, at)| (size, at as u64));
        put_number(&mut b, at);
        put_number(&mut b, size);
        last = key;
    }
    last = "";
    put_number(&mut b, data.opened.len() as u64);
    for (key, at) in &data.opened {
        put_key(&mut b, last, key);
        put_number(&mut b, *at as u64);
        last = key;
    }
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(&checksum(&b).to_le_bytes());
    out.extend(b);
    out
}

fn put_key(b: &mut Vec<u8>, last: &str, key: &str) {
    let mut same = last.bytes().zip(key.bytes()).take_while(|(a, b)| a == b).count();
    while !key.is_char_boundary(same) {
        same -= 1;
    }
    put_number(b, same as u64);
    put_bytes(b, &key.as_bytes()[same..]);
}

fn decode(raw: &[u8]) -> Option<Data> {
    let mut r = raw.strip_prefix(MAGIC)?;
    let sum = u32::from_le_bytes(r.take(4)?.try_into().ok()?);
    if checksum(r) != sum {
        return None;
    }
    let r = &mut r;
    let mut data = Data::default();
    let mut key = String::new();
    for _ in 0..r.number()? {
        get_key(r, &mut key)?;
        let (size, unreadable, dirs) = (r.number()?, r.number()? as u32, r.number()? as u32);
        let at = r.number()? as i64;
        let (prev_at, prev) = (r.number()? as i64, r.number()?);
        let prev = (prev_at != 0).then_some((prev, prev_at));
        data.folders.insert(key.clone(), Sized { size, unreadable, dirs, at, prev });
    }
    key.clear();
    for _ in 0..r.number()? {
        get_key(r, &mut key)?;
        data.opened.insert(key.clone(), r.number()? as i64);
    }
    Some(data)
}

fn get_key(r: &mut &[u8], key: &mut String) -> Option<()> {
    let same = usize::try_from(r.number()?).ok()?;
    key.get(same..)?;
    key.truncate(same);
    key.push_str(&r.string()?);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    const SEP: char = SEPARATOR;
    const HOUR: i64 = 3600;

    fn key(path: &str) -> String {
        let base = if cfg!(windows) { "c:\\" } else { "/" };
        format!("{base}{}", path.replace('/', &SEP.to_string()))
    }

    fn node(name: &str, parent: usize, size: u64) -> Node {
        Node { name: name.into(), parent, size, unreadable: 0, dirs: 1 }
    }

    fn keys(c: &mut Cache) -> Vec<String> {
        c.data().folders.keys().cloned().collect()
    }

    #[test]
    fn sizes_survive_being_put_away_and_a_restart() {
        let dir = TempDir::new();
        let path = dir.path().join("sub/cache");
        let mut c = Cache::open(path.clone()).unwrap();
        let now = unix_time() as i64;
        let s = Sized { size: 1 << 40, unreadable: 3, dirs: 9, at: 1_800_000_000, prev: Some((7, 1_700_000_000)) };
        c.put(&key("home/año"), s);
        c.put(&key("home/añadido"), Sized { prev: None, ..s });
        c.put(&key(""), Sized::default());
        c.opened(&key("home"), now - 13 * 86_400);
        c.opened(&key("srv"), now - 14 * 86_400);
        c.rest();
        assert!(c.data.is_some(), "not before it is saved");
        c.save().unwrap();
        c.rest();
        assert!(c.data.is_none());
        for mut c in [c, Cache::open(path.clone()).unwrap()] {
            assert_eq!(c.get(&key("home/año")), Some(s));
            assert_eq!(c.get(&key("home/añadido")), Some(Sized { prev: None, ..s }));
            assert_eq!(c.data().opened, BTreeMap::from([(key("home"), now - 13 * 86_400)]), "the other is forgotten");
            assert_eq!(c.children(&key("home")).len(), 2);
        }

        let raw = fs::read(&path).unwrap();
        for bad in [&b"a gob from the version before"[..], &raw[..raw.len() - 1], b"", b"KANSHIC2"] {
            fs::write(&path, bad).unwrap();
            assert!(keys(&mut Cache::open(path.clone()).unwrap()).is_empty());
        }
        assert!(Cache::open(dir.file("file", 1).join("cache")).is_err());
    }

    #[test]
    fn a_file_that_cannot_be_read_is_kept() {
        let dir = TempDir::new();
        let (path, aside) = (dir.path().join("cache"), dir.path().join("aside"));
        let mut c = Cache::open(path.clone()).unwrap();
        c.put(&key("a/x"), Sized { size: 5, ..Sized::default() });
        c.put(&key("a/y"), Sized { size: 6, ..Sized::default() });
        c.save().unwrap();
        c.rest();
        // A folder in its place cannot be read, whoever asks.
        fs::rename(&path, &aside).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(c.get(&key("a/x")), None);
        c.put(&key("a/y"), Sized { size: 7, ..Sized::default() });
        assert!(c.save().is_err());
        fs::remove_dir(&path).unwrap();
        fs::rename(&aside, &path).unwrap();
        c.save().unwrap();
        for mut c in [c, Cache::open(path.clone()).unwrap()] {
            assert_eq!(["a/x", "a/y"].map(|k| c.get(&key(k)).map(|s| s.size)), [Some(5), Some(7)]);
        }

        // Replacing it would work here, and is not done.
        #[cfg(unix)]
        {
            let circle = dir.path().join("circle");
            std::os::unix::fs::symlink("circle", &circle).unwrap();
            assert!(Cache::open(circle.clone()).is_err());
            assert!(fs::symlink_metadata(&circle).unwrap().is_symlink());
        }
    }

    #[test]
    fn a_walk_replaces_what_was_there_but_not_other_roots() {
        let mut c = Cache::default();
        for k in ["", "mnt", "mnt/old", "mnt/old/x", "mnt/data", "mnt/data/films", "mnt-two", "srv"] {
            c.put(&key(k), Sized { size: 5, at: 100, ..Sized::default() });
        }
        let roots = [key(""), key("mnt/data")];
        c.store(&key("mnt"), &[node("mnt", 0, 30), node("new", 0, 20), node("old", 0, 10)], 200, &roots);
        assert_eq!(
            keys(&mut c),
            ["", "mnt", "mnt-two", "mnt/data", "mnt/data/films", "mnt/new", "mnt/old", "srv"].map(key)
        );
        assert_eq!(c.get(&key("mnt")).unwrap().size, 30);
        assert_eq!(c.get(&key("mnt/data")).unwrap().size, 5);

        let present = HashSet::from([name_key("srv"), name_key("mnt-two")]);
        c.prune(&key(""), &present, &roots);
        assert_eq!(keys(&mut c), ["", "mnt-two", "mnt/data", "mnt/data/films", "srv"].map(key));
        c.prune(&key("mnt"), &HashSet::new(), &roots);
        assert!(c.get(&key("mnt/data")).is_some());
        c.store(&key(""), &[node("", 0, 1)], 300, &roots);
        assert_eq!(keys(&mut c), ["", "mnt/data", "mnt/data/films"].map(key));
    }

    #[test]
    fn growth_is_measured_against_a_size_an_hour_older() {
        let mut c = Cache::default();
        let mut store = |size, at| {
            c.store(&key("a"), &[node("a", 0, size)], at, &[]);
            c.get(&key("a")).unwrap().prev
        };
        assert_eq!(store(10, 1000), None);
        assert_eq!(store(11, 1060), None, "too soon to compare");
        assert_eq!(store(12, 1060 + HOUR), Some((11, 1060)));
        assert_eq!(store(13, 1070 + HOUR), Some((11, 1060)), "keeps what it was compared with");
        assert_eq!(store(14, 1070 + 3 * HOUR), Some((13, 1070 + HOUR)));
    }

    #[test]
    fn folders_opened_lately_come_due() {
        let six = Duration::from_secs(6 * 3600);
        let mut c = Cache::default();
        let now = 100 * 86_400;
        let sized = |age: i64, dirs| Sized { at: now - age * HOUR, dirs, ..Sized::default() };
        c.put(&key("a/old"), sized(5, 10));
        c.put(&key("a/new"), sized(1, 10));
        c.put(&key("a/huge"), sized(23, 700_000));
        c.put(&key("a/new/deeper"), sized(50, 10));
        c.put(&key("b/ahead"), sized(-1, 10));
        c.put(&key("b/x"), sized(5, 10));
        c.put(&key("c/x"), sized(5, 10));
        assert_eq!(c.due(now, six), (vec![], None));
        c.opened(&key("a"), now - 10 * 86_400);
        c.opened(&key("b"), now - 86_400);
        c.opened(&key("c"), now - 15 * 86_400);
        c.put(&key("top"), sized(5, 10));
        c.opened(&key(""), now + 15 * 86_400); // as the clock had it for a while
        let (due, next) = c.due(now, six);
        assert_eq!(due, [key("b/ahead"), key("b/x"), key("a/old")]);
        assert_eq!(next, Some(now + HOUR), "the huge one, a day after it was last measured");
    }
}
