//! Keeps what the dashboard showed, so the page can be scrolled back through
//! it, across restarts and updates.
//!
//! Records go to one file per day (and a new one on every start), named after
//! the unix time of the first. A record is a line: its time, CPU% and RAM% as
//! plain text, then the reading as JSON. They are gathered in memory and
//! written every few minutes as one compressed block, so there are few writes,
//! a crash costs minutes and nothing else, and any one reading can be had by
//! unpacking the block it is in and no more.
//!
//! Beside each file is an index with a dozen bytes per record: the time, the
//! two numbers the timeline draws, and where its block starts. A month of them
//! is a megabyte, read when somebody opens the timeline, so nothing of the
//! history is kept in memory. An index that is missing is made again from the
//! records, which is also how files from before there were any are read.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::bufread::GzDecoder;
use flate2::write::GzEncoder;
use serde::ser::{Serialize, Serializer};

use crate::log;

const DATA: &str = "jsonl.gz";
const INDEX: &str = "idx";
const MAGIC: &[u8; 8] = b"KANSHIH1";
const ENTRY: usize = 12;

/// What a crash can cost, in seconds.
const FLUSH_EVERY: i64 = 300;
/// Records that could not be written are kept for the next try, up to here.
const MAX_PENDING: usize = 4 << 20;

/// A record dated further ahead of the clock than this is refused. A machine
/// without a battery for its clock can start years off, and since records are
/// in order one of those would hide every real one after it.
const MAX_AHEAD: i64 = 300;

const DAY: i64 = 86_400;

/// One record as the timeline draws it. The numbers are tenths of a percent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub t: i64,
    pub cpu: u16,
    pub mem: u16,
}

/// Written as [t, cpu, mem]: names would be most of what is sent.
impl Serialize for Point {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        (self.t, f64::from(self.cpu) / 10.0, f64::from(self.mem) / 10.0).serialize(s)
    }
}

struct Entry {
    point: Point,
    /// Where the block it is in starts.
    block: u32,
}

/// A record that is not on disk yet.
struct Pending {
    point: Point,
    line: Vec<u8>,
}

pub struct Store {
    dir: PathBuf,
    keep: i64,
    /// When each file starts, in order. Those dated in the future are left
    /// alone and not in here.
    segments: Vec<i64>,
    /// The last of them is this process's own, to add to.
    open: bool,
    pending: Vec<Pending>,
    pending_size: usize,
    last: i64,
    refused: bool,
}

impl Store {
    pub fn open(dir: &Path, days: f64, now: i64) -> io::Result<Store> {
        fs::create_dir_all(dir)?;
        // Better to hear about a folder that cannot be written to now than at
        // the first record.
        let probe = dir.join("probe.tmp");
        fs::write(&probe, b"")?;
        let _ = fs::remove_file(probe);

        let names = fs::read_dir(dir)?.flatten().map(|e| e.file_name().to_string_lossy().into_owned());
        let mut segments: Vec<i64> =
            names.filter_map(|n| n.strip_suffix(DATA)?.strip_suffix('.')?.parse().ok()).collect();
        segments.sort_unstable();
        let known = segments.partition_point(|s| *s <= now + MAX_AHEAD);
        if known < segments.len() {
            let n = segments.len() - known;
            log!("history: ignoring {n} files dated in the future; was the clock wrong when they were written?");
            segments.truncate(known);
        }
        let mut s = Store {
            dir: dir.to_path_buf(),
            keep: 0,
            segments,
            open: false,
            pending: Vec::new(),
            pending_size: 0,
            last: 0,
            refused: false,
        };
        s.set_days(days, now);
        for start in &s.segments {
            if !s.path(*start, INDEX).exists()
                && let Err(e) = s.rebuild_index(*start)
            {
                log!("history: {}: {e}", s.path(*start, DATA).display());
            }
        }
        let limit = now + MAX_AHEAD;
        let newest = |start: &i64| s.entries(*start).iter().map(|e| e.point.t).filter(|t| *t <= limit).max();
        s.last = s.segments.iter().rev().find_map(newest).unwrap_or(0);
        Ok(s)
    }

    pub fn set_days(&mut self, days: f64, now: i64) {
        self.keep = (days * DAY as f64) as i64;
        self.prune(now);
    }

    fn path(&self, start: i64, ext: &str) -> PathBuf {
        self.dir.join(format!("{start}.{ext}"))
    }

    /// Deletes what is too old. A file goes once the one after it starts before
    /// the cutoff too, so one that has anything left in it is kept whole.
    fn prune(&mut self, now: i64) {
        let cutoff = now - self.keep;
        let gone = self.segments.iter().skip(1).take_while(|s| **s <= cutoff).count();
        for start in self.segments.drain(..gone).collect::<Vec<_>>() {
            for ext in [DATA, INDEX] {
                match fs::remove_file(self.path(start, ext)) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => log!("history: {e}"),
                    _ => {}
                }
            }
        }
    }

    /// Adds a record. One that is not after the last, because the clock was
    /// set back, is dropped, and so is one from the future.
    pub fn add(&mut self, t: i64, clock: i64, cpu: f64, mem: f64, reading: &[u8]) -> io::Result<()> {
        if t > clock + MAX_AHEAD {
            if !self.refused {
                self.refused = true;
                log!("history: not recording what is {} s ahead of the clock", t - clock);
            }
            return Ok(());
        }
        if t <= self.last {
            return Ok(());
        }
        let point = Point { t, cpu: tenths(cpu), mem: tenths(mem) };
        let mut line = format!("{t}\t{cpu:.1}\t{mem:.1}\t").into_bytes();
        line.extend_from_slice(reading);
        line.push(b'\n');
        self.last = t;
        self.pending_size += line.len();
        self.pending.push(Pending { point, line });
        if t - self.pending[0].point.t >= FLUSH_EVERY { self.flush() } else { Ok(()) }
    }

    /// Writes out what is only in memory.
    pub fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let result = self.write();
        if result.is_err() {
            // What did get written may end anywhere, so nothing is added to
            // that file again. The next try starts another.
            self.open = false;
        }
        if result.is_ok() || self.pending_size > MAX_PENDING {
            self.pending = Vec::new();
            self.pending_size = 0;
        }
        result
    }

    fn write(&mut self) -> io::Result<()> {
        let first = self.pending[0].point.t;
        let mut packed = GzEncoder::new(Vec::with_capacity(self.pending_size / 8), Compression::new(6));
        self.pending.iter().try_for_each(|p| packed.write_all(&p.line))?;
        let packed = packed.finish()?;

        let current = self.segments.last().copied().filter(|s| self.open && s / DAY == first / DAY);
        let start = current.unwrap_or(first);
        if current.is_none() {
            OpenOptions::new().write(true).create_new(true).open(self.path(start, DATA))?;
            fs::write(self.path(start, INDEX), MAGIC)?;
            self.segments.push(start);
            self.open = true;
            self.prune(first);
        }
        let mut data = OpenOptions::new().append(true).open(self.path(start, DATA))?;
        let block = data.seek(SeekFrom::End(0))? as u32;
        data.write_all(&packed)?;
        let entries = self.pending.iter().flat_map(|p| encode(&Entry { point: p.point, block }));
        OpenOptions::new().append(true).open(self.path(start, INDEX))?.write_all(&entries.collect::<Vec<u8>>())
    }

    /// Reads one file's index. Whatever is wrong with it, what can be read is.
    fn entries(&self, start: i64) -> Vec<Entry> {
        let raw = fs::read(self.path(start, INDEX)).unwrap_or_default();
        let entries = raw.strip_prefix(MAGIC).unwrap_or_default().as_chunks().0.iter().map(decode);
        // The clock may have been set back or ahead in the middle of it.
        let mut last = start - 1;
        entries
            .filter(|e| {
                e.point.t > last && {
                    last = e.point.t;
                    true
                }
            })
            .collect()
    }

    fn rebuild_index(&self, start: i64) -> io::Result<()> {
        let raw = fs::read(self.path(start, DATA))?;
        let mut out = MAGIC.to_vec();
        let mut rest = &raw[..];
        while !rest.is_empty() {
            let block = (raw.len() - rest.len()) as u32;
            let mut unpacked = BufReader::new(GzDecoder::new(rest));
            let mut line = Vec::new();
            while let Ok(1..) = unpacked.read_until(b'\n', &mut line) {
                if let Some((point, _)) = parse(&line) {
                    out.extend(encode(&Entry { point, block }));
                }
                line.clear();
            }
            let mut left = unpacked.into_inner();
            // A crash cuts it short, and then there is nothing after it.
            if left.read(&mut [0]).is_err() {
                break;
            }
            rest = left.into_inner();
        }
        fs::write(self.path(start, INDEX), out)
    }

    /// The files that may have a record in [from, to], in order.
    fn between(&self, from: i64, to: i64) -> impl Iterator<Item = i64> {
        let lo = self.segments.partition_point(|s| *s <= from).saturating_sub(1);
        let hi = self.segments.partition_point(|s| *s <= to);
        self.segments[lo..hi.max(lo)].iter().copied()
    }

    /// The first and the last record there are.
    pub fn span(&self) -> Option<(i64, i64)> {
        let first = self.segments.iter().find_map(|s| Some(self.entries(*s).first()?.point.t));
        let first = first.or(self.pending.first().map(|p| p.point.t))?;
        Some((first.max(self.last - self.keep), self.last))
    }

    /// The records in [from, to]. Of more than `n` the range is cut into that
    /// many parts and each keeps its highest CPU and RAM, because a spike is
    /// what a timeline has to show and averaging would sand it off. Parts with
    /// nothing in them are left out, so a gap stays a gap.
    pub fn series(&self, from: i64, to: i64, n: usize) -> Vec<Point> {
        if from > to || n == 0 {
            return Vec::new();
        }
        let from = from.max(self.last - self.keep);
        let stored = self.between(from, to).flat_map(|s| self.entries(s)).map(|e| e.point);
        let all = stored.chain(self.pending.iter().map(|p| p.point));
        let mut points: Vec<Point> = all.filter(|p| p.t >= from && p.t <= to.min(self.last)).collect();
        if points.len() <= n {
            return points;
        }
        // Cut at the same times whatever the range starts at, so a chart that
        // moves along with the clock keeps its shape.
        let width = to.saturating_sub(from) / (n as i64 - 1).max(1) + 1;
        let part = |p: &Point| p.t / width;
        points.dedup_by(|p, kept| {
            let same = part(p) == part(kept);
            if same {
                // It takes the time of its CPU peak, so picking it opens the
                // record that has the spike.
                if p.cpu > kept.cpu {
                    (kept.t, kept.cpu) = (p.t, p.cpu);
                }
                kept.mem = kept.mem.max(p.mem);
            }
            same
        });
        points
    }

    /// Finds a record and reads it back: the one nearest to `t`, or the last
    /// before it (-1) or the first after it (1).
    pub fn at(&self, t: i64, dir: i32) -> Option<(i64, Vec<u8>)> {
        let before = |limit: i64| {
            let pending = self.pending.iter().rev().map(|p| p.point.t).find(|x| *x <= limit);
            let mut older = self.segments.iter().rev().filter(|s| **s <= limit);
            pending.or_else(|| older.find_map(|s| self.newest(*s, limit)))
        };
        let after = |limit: i64| {
            let stored = self
                .between(limit, self.last)
                .find_map(|s| self.entries(s).iter().map(|e| e.point.t).find(|x| *x >= limit && *x <= self.last));
            stored.or_else(|| self.pending.iter().map(|p| p.point.t).find(|x| *x >= limit))
        };
        let found = match dir {
            -1 => before(t.saturating_sub(1))?,
            1 => after(t.saturating_add(1))?,
            _ => match (before(t.min(self.last)), after(t)) {
                (Some(b), Some(a)) => {
                    if t - b < a - t {
                        b
                    } else {
                        a
                    }
                }
                (b, a) => b.or(a)?,
            },
        };
        Some((found, self.read(found)?))
    }

    fn newest(&self, start: i64, limit: i64) -> Option<i64> {
        self.entries(start).iter().rev().map(|e| e.point.t).find(|t| *t <= limit)
    }

    fn read(&self, t: i64) -> Option<Vec<u8>> {
        if let Some(p) = self.pending.iter().find(|p| p.point.t == t) {
            return parse(&p.line).map(|(_, reading)| reading.to_vec());
        }
        let start = *self.segments.iter().rev().find(|s| **s <= t)?;
        let entries = self.entries(start);
        let entry = &entries[entries.binary_search_by_key(&t, |e| e.point.t).ok()?];
        let mut data = File::open(self.path(start, DATA)).ok()?;
        data.seek(SeekFrom::Start(entry.block.into())).ok()?;
        let mut block = BufReader::new(GzDecoder::new(BufReader::new(data)));
        let mut line = Vec::new();
        while block.read_until(b'\n', &mut line).ok()? > 0 {
            match parse(&line) {
                Some((p, reading)) if p.t == t => return Some(reading.to_vec()),
                _ => line.clear(),
            }
        }
        None
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        if let Err(e) = self.flush() {
            log!("history: {e}");
        }
    }
}

fn tenths(v: f64) -> u16 {
    (v * 10.0).round() as u16
}

fn encode(e: &Entry) -> [u8; ENTRY] {
    let mut b = [0; ENTRY];
    b[..4].copy_from_slice(&(e.point.t as u32).to_le_bytes());
    b[4..6].copy_from_slice(&e.point.cpu.to_le_bytes());
    b[6..8].copy_from_slice(&e.point.mem.to_le_bytes());
    b[8..].copy_from_slice(&e.block.to_le_bytes());
    b
}

fn decode(b: &[u8; ENTRY]) -> Entry {
    let (half, whole) = (
        |i: usize| u16::from_le_bytes([b[i], b[i + 1]]),
        |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]),
    );
    Entry { point: Point { t: whole(0).into(), cpu: half(4), mem: half(6) }, block: whole(8) }
}

/// Splits a line into its summary and the reading. One cut short by a crash
/// stops before the closing brace.
fn parse(line: &[u8]) -> Option<(Point, &[u8])> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let mut parts = line.splitn(4, |b| *b == b'\t');
    let mut number = || std::str::from_utf8(parts.next()?).ok()?.parse::<f64>().ok();
    let (t, cpu, mem) = (number()?, number()?, number()?);
    let reading = parts.next().filter(|r| r.starts_with(b"{") && r.ends_with(b"}"))?;
    Some((Point { t: t as i64, cpu: tenths(cpu), mem: tenths(mem) }, reading))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    const NOW: i64 = 1_800_000_000;

    fn open(dir: &TempDir, days: f64) -> Store {
        Store::open(dir.path(), days, NOW).unwrap()
    }

    fn reading(n: i64) -> Vec<u8> {
        format!("{{\"n\":{n},\"text\":\"tab \\t and more\"}}").into_bytes()
    }

    fn add(s: &mut Store, t: i64, n: i64) {
        s.add(t, NOW, n as f64, 50.0, &reading(n)).unwrap();
    }

    fn times(s: &Store) -> Vec<i64> {
        s.series(0, i64::MAX, usize::MAX).iter().map(|p| p.t).collect()
    }

    fn files(dir: &TempDir) -> usize {
        fs::read_dir(dir.path()).unwrap().count()
    }

    /// A file as the versions in Go wrote them: one block for all of it,
    /// flushed after every line.
    fn write_old(dir: &TempDir, records: &[i64], torn: bool) {
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        for t in records {
            writeln!(gz, "{t}\t1.0\t2.0\t{{\"n\":{t}}}").unwrap();
            gz.flush().unwrap();
        }
        let raw = if torn { gz.get_ref().clone() } else { gz.finish().unwrap() };
        fs::write(dir.path().join(format!("{}.{DATA}", records[0])), raw).unwrap();
    }

    #[test]
    fn records_read_back_before_and_after_a_restart() {
        let dir = TempDir::new();
        let mut s = open(&dir, 30.0);
        // Over midnight, and more than one block.
        let base = NOW - NOW % DAY - 600;
        for i in 0..40 {
            add(&mut s, base + i * 30, i);
        }
        for restarted in [false, true] {
            if restarted {
                drop(s);
                s = open(&dir, 30.0);
            }
            assert_eq!(times(&s).len(), 40);
            assert_eq!(s.span(), Some((base, base + 39 * 30)));
            let t5 = base + 5 * 30;
            for (t, d, want) in [
                (t5, 0, 5),
                (t5 + 1, 0, 5),
                (t5 + 20, 0, 6),
                (t5, -1, 4),
                (t5, 1, 6),
                (0, 0, 0),
                (i64::MAX, 0, 39),
                (base + 38 * 30, 1, 39),
            ] {
                assert_eq!(s.at(t, d), Some((base + want * 30, reading(want))), "{t} {d}");
            }
            for i in 0..40 {
                assert_eq!(s.at(base + i * 30, 0).unwrap().1, reading(i));
            }
            assert!(s.at(base, -1).is_none() && s.at(base + 39 * 30, 1).is_none());
        }
        assert_eq!(files(&dir), 4, "two days, each with its index");
    }

    #[test]
    fn files_from_before_there_was_an_index_are_read() {
        let dir = TempDir::new();
        let base = NOW - 7200;
        write_old(&dir, &[base, base + 30, base + 60], false);
        write_old(&dir, &[base + 3600, base + 3630], true);
        let mut s = open(&dir, 1.0);
        add(&mut s, base + 3660, 9);
        assert_eq!(times(&s), [0, 30, 60, 3600, 3630, 3660].map(|d| base + d));
        let old = |d: i64| Some((base + d, format!("{{\"n\":{}}}", base + d).into_bytes()));
        assert_eq!(s.at(base + 60, 0), old(60));
        assert_eq!(s.at(base + 3630, 0), old(3630), "up to where the crash cut it");
        assert_eq!(s.series(base, base, 9)[0], Point { t: base, cpu: 10, mem: 20 });
        drop(s);

        // The same when the index of a file with many blocks is lost.
        let mut s = open(&dir, 1.0);
        (0..30).for_each(|i| add(&mut s, base + 4000 + i * 100, i));
        drop(s);
        for e in fs::read_dir(dir.path()).unwrap().flatten().filter(|e| e.path().extension().unwrap() == INDEX) {
            fs::remove_file(e.path()).unwrap();
        }
        let s = open(&dir, 1.0);
        assert_eq!(times(&s).len(), 36);
        assert_eq!(s.at(base + 4000 + 2900, 0).unwrap().1, reading(29));
    }

    #[test]
    fn what_is_too_old_is_deleted() {
        let dir = TempDir::new();
        let mut s = open(&dir, 3.0);
        for d in (0..10).rev() {
            (0..12).for_each(|i| add(&mut s, NOW - d * DAY + i * 30 - 400, d));
        }
        drop(s);
        assert_eq!(files(&dir), 2 * 4);
        let mut s = open(&dir, 3.0);
        let first = s.span().unwrap().0;
        assert!(first >= NOW - 3 * DAY - 400 && times(&s)[0] >= first);
        s.set_days(1.0, NOW);
        assert_eq!(files(&dir), 2 * 2);
        assert!(s.span().unwrap().0 >= NOW - DAY - 400);
    }

    #[test]
    fn a_long_range_keeps_its_peaks() {
        let dir = TempDir::new();
        let mut s = open(&dir, 1.0);
        let base = NOW - 3600;
        for i in 0..100 {
            s.add(base + i, NOW, if i == 37 { 99.0 } else { 1.0 }, if i == 40 { 80.0 } else { 50.0 }, b"{}").unwrap();
        }
        let points = s.series(base, base + 99, 10);
        assert!((8..=10).contains(&points.len()));
        let peak = points.iter().find(|p| p.cpu == 990).unwrap();
        assert_eq!((peak.t, peak.mem), (base + 37, 800));
        assert_eq!(serde_json::to_string(peak).unwrap(), format!("[{},99.0,80.0]", base + 37));
        assert_eq!(s.series(base + 1, base + 100, 10)[2..], points[2..], "cut at the same times");
        assert!(s.series(base + 90, base + 10, 10).is_empty(), "the wrong way round");
        // A gap stays one.
        s.add(base + 3000, NOW, 1.0, 1.0, b"{}").unwrap();
        assert_eq!(s.series(base, base + 3000, 100).len(), 5);
    }

    #[test]
    fn records_from_the_future_do_not_hide_real_ones() {
        let dir = TempDir::new();
        let (base, future) = (NOW - 3600, NOW + 400 * DAY);
        write_old(&dir, &[base, base + 30], false);
        write_old(&dir, &[base + 60, future], false); // the clock jumped half-way
        write_old(&dir, &[future + 30, future + 60], false);
        let mut s = open(&dir, 7.0);
        add(&mut s, future, 1);
        add(&mut s, base + 90, 9);
        add(&mut s, base + 80, 8); // set back a little
        assert_eq!(times(&s), [0, 30, 60, 90].map(|d| base + d));
        assert_eq!(s.at(NOW, 0).unwrap().1, reading(9));
        assert_eq!(s.at(base + 60, 1).unwrap().0, base + 90);
        drop(s);
        assert!(dir.path().join(format!("{}.{DATA}", future + 30)).exists(), "left alone");
    }

    #[test]
    fn a_disk_that_was_full_costs_nothing_once_there_is_room() {
        let dir = TempDir::new();
        let sub = dir.path().join("history");
        let mut s = Store::open(&sub, 7.0, NOW).unwrap();
        let base = NOW - 3600;
        let mut failed = 0;
        for i in 0..60 {
            if i == 15 {
                fs::rename(&sub, dir.path().join("away")).unwrap(); // stands in for one that is full
            }
            if i == 35 {
                fs::rename(dir.path().join("away"), &sub).unwrap();
            }
            failed += usize::from(s.add(base + i * 30, NOW, 1.0, 1.0, &reading(i)).is_err());
        }
        assert!(failed > 0);
        drop(s);
        let s = Store::open(&sub, 7.0, NOW).unwrap();
        assert_eq!(times(&s).len(), 60);
        assert_eq!(s.at(base + 20 * 30, 0).unwrap().1, reading(20));
        assert!(Store::open(&dir.file("file", 1), 7.0, NOW).is_err());
    }
}
