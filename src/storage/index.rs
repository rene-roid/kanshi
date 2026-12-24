//! What a walk leaves behind for the next one.
//!
//! Looking at every file to read its size is most of what a walk costs. A
//! folder's ctime moves whenever something is added to it, removed from it or
//! renamed in it, and unlike its mtime cannot be set by hand. So a folder with
//! the inode and ctime it had last time holds the same files and folders, and
//! what is recorded of it stands: it does not even have to be opened unless
//! there are folders in it.
//!
//! What the ctime does not show is a file inside being written to. Files that
//! were written lately, and large ones, are listed by name and looked at every
//! time; and a folder is walked in full every so often whatever its index says.
//!
//! The file is a stream in the order folders are walked, each before the ones
//! inside it, which are in the order of their inode numbers. A walk reads the
//! last one alongside the disk while it writes the next, so neither is ever in
//! memory whole, however many folders there are.

use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::codec::{Decode, checksum, put_bytes, put_number};
use crate::sys;

const MAGIC: &[u8; 8] = b"KANSHIX3";

/// A walk starts over after this long. A file that is neither recent nor large
/// and grows in place is only noticed then, or by a rescan.
pub const FULL_EVERY: Duration = Duration::from_secs(7 * 86_400);

/// Below this, walking the folder in full is as quick as reading an index.
const WORTH_KEEPING: usize = 500;

/// Written in blocks that each carry a checksum, so what has been used is
/// always known to be sound; a damaged block ends the stream there.
const BLOCK: usize = 64 * 1024;
const MAX_BLOCK: usize = 64 * 1024 * 1024;

/// Sizes are whole numbers of these, which is how the kernel counts them.
const UNIT: u64 = 512;

/// What is known of one folder. A walk reuses one of these throughout.
#[derive(Default, Debug, PartialEq)]
pub struct Record {
    pub ctime: i64,
    /// It has to be read again whatever its ctime says: it changed moments
    /// before it was read, could not be opened, has something in it that was
    /// left out, or too many files that may be growing.
    pub look_again: bool,
    /// What its files take up, other than the hard-linked ones.
    pub size: u64,
    /// Files with other hard links, as inode and size: which of the links is
    /// counted depends on the rest of the walk.
    pub links: Vec<(u64, u64)>,
    /// Files that may well be growing. Their size is included in `size`.
    pub hot: Vec<(Name, u64)>,
    /// The folders in it, by inode.
    pub kids: Vec<Kid>,
    pub names: Vec<u8>,
}

/// A folder in another one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Kid {
    pub ino: u64,
    pub name: Name,
    /// As the walk that is under way found it. Not kept here: the folder's own
    /// record has the one it was read at.
    pub ctime: i64,
}

/// A name in Record::names.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Name(u32, u32);

impl Record {
    pub fn clear(&mut self) {
        (self.ctime, self.look_again, self.size) = (0, false, 0);
        self.links.clear();
        self.hot.clear();
        self.kids.clear();
        self.names.clear();
    }

    pub fn add_name(&mut self, name: &[u8]) -> Name {
        self.names.extend_from_slice(name);
        Name((self.names.len() - name.len()) as u32, name.len() as u32)
    }

    pub fn name(&self, n: Name) -> &[u8] {
        &self.names[n.0 as usize..(n.0 + n.1) as usize]
    }
}

/// What the head of an index says.
#[derive(Clone, Debug, PartialEq)]
pub struct Head {
    /// The folder that was walked, as a cache key.
    pub key: String,
    pub dev: u64,
    /// When the last full walk started, and the one that wrote this. Unix
    /// nanoseconds.
    pub full_at: i64,
    pub pass_at: i64,
    /// Bytes that may have been counted twice since the full walk.
    pub doubt: u64,
}

impl Head {
    /// Whether it is recent enough to walk from. One dated ahead of the clock
    /// is not: nothing says how old it really is, nor what was given another
    /// name since.
    fn usable(&self, now: i64) -> bool {
        now >= self.full_at.max(self.pass_at) && now - self.full_at <= FULL_EVERY.as_nanos() as i64
    }

    /// The start of the file. It takes the same room whatever the doubt.
    fn encode(&self) -> Vec<u8> {
        let mut body = self.doubt.to_le_bytes().to_vec();
        for n in [self.dev, self.full_at as u64, self.pass_at as u64] {
            put_number(&mut body, n);
        }
        put_bytes(&mut body, self.key.as_bytes());
        let mut out = MAGIC.to_vec();
        frame(&mut out, &body);
        out
    }
}

/* ── writing ────────────────────────────────────────────────────────────── */

pub struct Writer {
    path: PathBuf,
    tmp: PathBuf,
    /// Only created once there is enough to write.
    file: Option<File>,
    pub head: Head,
    buf: Vec<u8>,
    records: usize,
    failed: Option<io::Error>,
}

impl Writer {
    pub fn record(&mut self, r: &Record) {
        self.records += 1;
        let b = &mut self.buf;
        b.extend_from_slice(&r.ctime.to_le_bytes());
        let has = |yes: bool, bit: u8| if yes { bit } else { 0 };
        b.push(
            has(r.look_again, 1) | has(!r.links.is_empty(), 2) | has(!r.hot.is_empty(), 4) | has(!r.kids.is_empty(), 8),
        );
        put_number(b, r.size / UNIT);
        if !r.links.is_empty() {
            put_number(b, r.links.len() as u64);
            for (ino, size) in &r.links {
                put_number(b, *ino);
                put_number(b, size / UNIT);
            }
        }
        if !r.hot.is_empty() {
            put_number(b, r.hot.len() as u64);
            for (name, size) in &r.hot {
                put_bytes(b, r.name(*name));
                put_number(b, size / UNIT);
            }
        }
        if !r.kids.is_empty() {
            put_number(b, r.kids.len() as u64);
            let mut last = 0;
            for kid in &r.kids {
                put_number(b, kid.ino - last);
                put_bytes(b, r.name(kid.name));
                last = kid.ino;
            }
        }
        if b.len() >= BLOCK {
            self.write_out();
        }
    }

    fn write_out(&mut self) {
        if self.failed.is_none()
            && let Err(e) = self.try_write_out()
        {
            self.failed = Some(e);
        }
        self.buf.clear();
    }

    fn try_write_out(&mut self) -> io::Result<()> {
        let file = match &mut self.file {
            Some(f) => f,
            None => {
                fs::create_dir_all(self.tmp.parent().unwrap_or(Path::new(".")))?;
                let f = self.file.insert(File::create(&self.tmp)?);
                f.write_all(&self.head.encode())?;
                f
            }
        };
        let mut out = Vec::with_capacity(self.buf.len() + 8);
        frame(&mut out, &self.buf);
        file.write_all(&out)
    }

    /// Puts the index in place of the last one. A walk too small to be worth
    /// one leaves none.
    fn finish(mut self) -> io::Result<bool> {
        if self.records < WORTH_KEEPING {
            let _ = fs::remove_file(&self.path);
            return Ok(false);
        }
        self.write_out();
        if let Some(e) = self.failed.take() {
            return Err(e);
        }
        if let Some(mut f) = self.file.take() {
            // The doubt is only known now.
            f.rewind()?;
            f.write_all(&self.head.encode())?;
            sys::drop_cache(&f);
        }
        fs::rename(&self.tmp, &self.path).map(|()| true)
    }
}

/// A walk that was given up on leaves nothing.
impl Drop for Writer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.tmp);
    }
}

fn frame(out: &mut Vec<u8>, body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&checksum(body).to_le_bytes());
    out.extend_from_slice(body);
}

/* ── reading ────────────────────────────────────────────────────────────── */

pub struct Stream {
    file: File,
    pub head: Head,
    buf: Vec<u8>,
    at: usize,
    /// Nothing more can be read: the end, or a block that is damaged.
    ended: bool,
}

impl Stream {
    fn open(path: &Path) -> Option<Stream> {
        let mut file = File::open(path).ok()?;
        let mut magic = [0u8; 8];
        file.read_exact(&mut magic).ok()?;
        let head = Head { key: String::new(), dev: 0, full_at: 0, pass_at: 0, doubt: 0 };
        let mut s = Stream { file, head, buf: Vec::new(), at: 0, ended: magic != *MAGIC };
        s.head = Head {
            doubt: u64::from_le_bytes(s.take(8)?.try_into().ok()?),
            dev: s.number()?,
            full_at: s.number()? as i64,
            pass_at: s.number()? as i64,
            key: s.string()?,
        };
        Some(s)
    }

    /// Adds the next block to what is left of the last one.
    fn fill(&mut self) -> Option<()> {
        self.buf.drain(..self.at);
        self.at = 0;
        let mut head = [0u8; 8];
        self.file.read_exact(&mut head).ok()?;
        let len = u32::from_le_bytes(head[..4].try_into().ok()?) as usize;
        if len > MAX_BLOCK {
            return None;
        }
        let start = self.buf.len();
        self.buf.resize(start + len, 0);
        self.file.read_exact(&mut self.buf[start..]).ok()?;
        (checksum(&self.buf[start..]).to_le_bytes() == head[4..]).then_some(())
    }

    /// Reads the next folder's record into `r`. False when there is none.
    pub fn next(&mut self, r: &mut Record) -> bool {
        r.clear();
        let ok = self.try_next(r).is_some();
        self.ended |= !ok;
        ok
    }

    fn try_next(&mut self, r: &mut Record) -> Option<()> {
        r.ctime = i64::from_le_bytes(self.take(8)?.try_into().ok()?);
        let has = self.take(1)?[0];
        r.look_again = has & 1 != 0;
        r.size = self.size()?;
        for _ in 0..if has & 2 != 0 { self.number()? } else { 0 } {
            r.links.push((self.number()?, self.size()?));
        }
        for _ in 0..if has & 4 != 0 { self.number()? } else { 0 } {
            let name = r.add_name(self.bytes()?);
            r.hot.push((name, self.size()?));
        }
        let mut ino = 0u64;
        for _ in 0..if has & 8 != 0 { self.number()? } else { 0 } {
            ino = ino.checked_add(self.number()?)?;
            let name = r.add_name(self.bytes()?);
            r.kids.push(Kid { ino, name, ctime: 0 });
        }
        Some(())
    }

    fn size(&mut self) -> Option<u64> {
        self.number()?.checked_mul(UNIT)
    }

    /// Passes over a folder that is gone, and everything that was in it.
    pub fn skip(&mut self, scratch: &mut Record) {
        let mut left = 1;
        while left > 0 && self.next(scratch) {
            left += scratch.kids.len();
            left -= 1;
        }
    }
}

impl Decode for Stream {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        while !self.ended && self.buf.len() - self.at < n {
            self.ended = n > MAX_BLOCK || self.fill().is_none();
        }
        if self.ended {
            return None;
        }
        self.at += n;
        Some(&self.buf[self.at - n..self.at])
    }
}

/* ── the folder they are kept in ────────────────────────────────────────── */

/// Where the index files live: one per walked folder, in a folder next to the
/// cache file.
pub struct Store {
    dir: PathBuf,
    /// When it was last tidied, in unix nanoseconds.
    tidied: i64,
}

const TIDY_EVERY: Duration = Duration::from_secs(86_400);

impl Store {
    pub fn new(cache: &Path) -> Store {
        let mut dir = cache.as_os_str().to_os_string();
        dir.push(".idx");
        Store { dir: dir.into(), tidied: 0 }
    }

    /// Named after a hash of the folder: a path can hold anything, and can be
    /// longer than a file name may be.
    fn path(&self, key: &str) -> PathBuf {
        let h = key.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
        self.dir.join(format!("{h:016x}.idx"))
    }

    /// The last walk's index of a folder, if it can be walked from.
    pub fn open(&self, key: &str, dev: u64, now: i64) -> Option<Stream> {
        Stream::open(&self.path(key)).filter(|s| s.head.key == key && s.head.dev == dev && s.head.usable(now))
    }

    pub fn create(&mut self, head: Head, now: i64) -> Writer {
        self.tidy(now);
        let path = self.path(&head.key);
        let tmp = path.with_extension("tmp");
        Writer { path, tmp, file: None, head, buf: Vec::with_capacity(BLOCK + 4096), records: 0, failed: None }
    }

    /// Keeps a finished index, and drops the ones of folders inside: this one
    /// covers them, and the same folders would be recorded once per level
    /// somebody happened to open. Not those of a disk mounted in there.
    pub fn keep(&mut self, w: Writer) -> io::Result<()> {
        let new = w.head.clone();
        if w.finish()? {
            for (path, head) in self.list() {
                if head.is_some_and(|h| h.key != new.key && h.dev == new.dev && super::below(&new.key, &h.key)) {
                    let _ = fs::remove_file(path);
                }
            }
        }
        Ok(())
    }

    /// Has the next walk of a folder start over.
    pub fn forget(&self, key: &str) {
        let _ = fs::remove_file(self.path(key));
    }

    /// The same for every folder a folder is in.
    pub fn forget_above(&self, key: &str) {
        let mut above = super::parent(key);
        while let Some(k) = above {
            self.forget(k);
            above = super::parent(k);
        }
    }

    fn list(&self) -> Vec<(PathBuf, Option<Head>)> {
        let files = fs::read_dir(&self.dir).into_iter().flatten().flatten().map(|e| e.path());
        files.map(|p| (p.clone(), Stream::open(&p).map(|s| s.head))).collect()
    }

    /// Clears out, once a day, what no walk will use again: an index that is
    /// too old or cannot be read, from an earlier version for one, and what a
    /// crash left half-written.
    fn tidy(&mut self, now: i64) {
        if now.abs_diff(self.tidied) < TIDY_EVERY.as_nanos() as u64 {
            return;
        }
        self.tidied = now;
        for (path, head) in self.list() {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let ours = name.ends_with(".idx") || name.ends_with(".tmp") || name.starts_with("tmp-");
            let useful = head.is_some_and(|h| h.usable(now) && self.path(&h.key) == path);
            if ours && !useful {
                let _ = fs::remove_file(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    const NOW: i64 = 1_800_000_000_000_000_000;

    fn head(key: &str) -> Head {
        Head { key: key.into(), dev: 7, full_at: NOW - 1000, pass_at: NOW, doubt: 0 }
    }

    /// Every folder but the first is in the first.
    fn write(store: &mut Store, key: &str, n: usize) {
        let mut w = store.create(head(key), NOW);
        let mut r = Record::default();
        for i in 1..n as u64 {
            let name = r.add_name(format!("folder number {i}").as_bytes());
            r.kids.push(Kid { ino: i * 3, name, ctime: 0 });
        }
        w.record(&r);
        for i in 1..n {
            r.clear();
            r.ctime = -(i as i64);
            r.look_again = i % 2 == 0;
            r.size = i as u64 * 1024;
            r.links.extend((0..i as u64 % 3).map(|l| (l, 1 << 50)));
            if i % 5 == 0 {
                let name = r.add_name(b"\xFFlog");
                r.hot.push((name, 4096));
            }
            w.record(&r);
        }
        w.head.doubt = n as u64;
        store.keep(w).unwrap();
    }

    #[test]
    fn records_read_back_in_order() {
        let dir = TempDir::new();
        let mut store = Store::new(&dir.path().join("cache"));
        write(&mut store, "/a", 5000);
        let mut s = store.open("/a", 7, NOW).unwrap();
        assert_eq!(s.head, Head { doubt: 5000, ..head("/a") });
        let mut r = Record::default();
        assert!(s.next(&mut r));
        assert_eq!((r.kids.len(), r.kids[4998].ino, r.name(r.kids[9].name)), (4999, 14997, &b"folder number 10"[..]));
        for _ in 0..9 {
            s.skip(&mut r);
        }
        assert!(s.next(&mut r));
        assert_eq!((r.ctime, r.look_again, r.size), (-10, true, 10_240));
        assert_eq!((&r.links[..], r.name(r.hot[0].0), r.hot[0].1), (&[(0, 1 << 50)][..], &b"\xFFlog"[..], 4096));
        for _ in 10..4999 {
            assert!(s.next(&mut r));
        }
        assert!(!s.next(&mut r) && !s.next(&mut r));
    }

    #[test]
    fn an_index_that_cannot_be_trusted_is_not_walked_from() {
        let dir = TempDir::new();
        let mut store = Store::new(&dir.path().join("cache"));
        write(&mut store, "/a", 5000);
        assert!(store.open("/a", 7, NOW).is_some());
        assert!(store.open("/b", 7, NOW).is_none(), "of another folder");
        assert!(store.open("/a", 8, NOW).is_none(), "on another filesystem");
        assert!(store.open("/a", 7, NOW + FULL_EVERY.as_nanos() as i64).is_none(), "too old");
        assert!(store.open("/a", 7, NOW - 1).is_none(), "from the future");
        let mut before = fs::read(store.path("/a")).unwrap();
        before[7] = b'2';
        for old in [&before[..], b"KIDX\x01\0\0\0 from another", b"", b"KANSHIX3", b"KANSHIX3\xFF\xFF\xFF\xFF1234"] {
            fs::write(store.path("/a"), old).unwrap();
            assert!(store.open("/a", 7, NOW).is_none());
        }
    }

    #[test]
    fn damage_ends_the_stream_where_it_is() {
        let dir = TempDir::new();
        let mut store = Store::new(&dir.path().join("cache"));
        write(&mut store, "/a", 20_000);
        let path = store.path("/a");
        let mut raw = fs::read(&path).unwrap();
        let count = |s: &mut Stream| {
            let mut r = Record::default();
            std::iter::from_fn(|| s.next(&mut r).then_some(())).count()
        };
        assert_eq!(count(&mut store.open("/a", 7, NOW).unwrap()), 20_000);
        let end = raw.len();
        raw[end - 100] ^= 1;
        fs::write(&path, &raw).unwrap();
        let n = count(&mut store.open("/a", 7, NOW).unwrap());
        assert!(n > 1 && n < 20_000, "{n}");
        fs::write(&path, &raw[..end / 2]).unwrap();
        assert!(count(&mut store.open("/a", 7, NOW).unwrap()) < n);
    }

    #[test]
    fn an_index_replaces_the_ones_inside_it() {
        let dir = TempDir::new();
        let mut store = Store::new(&dir.path().join("cache"));
        let keys = ["/a", "/a/b", "/ab"].map(|k| k.replace('/', std::path::MAIN_SEPARATOR_STR));
        let [a, inside, beside] = keys.each_ref().map(String::as_str);
        write(&mut store, inside, 600);
        write(&mut store, beside, 600);
        fs::write(store.dir.join("tmp-123"), "left by a crash").unwrap();
        fs::write(store.dir.join("0000000000000000.idx"), "KANSHIX2").unwrap();
        fs::write(store.dir.join("notes.txt"), "somebody else's").unwrap();
        store.tidied = 0;
        write(&mut store, a, 600);
        assert!(store.open(inside, 7, NOW).is_none() && store.open(beside, 7, NOW).is_some());
        assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 3);

        write(&mut store, a, 10);
        assert!(store.open(a, 7, NOW).is_none(), "not worth one any more");
        drop(store.create(head(beside), NOW));
        assert!(store.open(beside, 7, NOW).is_some(), "a walk given up on changes nothing");

        // A week on neither is of use, though it never stopped running.
        let later = NOW + 8 * TIDY_EVERY.as_nanos() as i64;
        drop(store.create(head(a), later));
        assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 1, "the notes");
    }
}
