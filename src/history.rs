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
//! history is kept in memory. An index that is missing or damaged is made again
//! from the records, which is also how files from before there were any are
//! read.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use flate2::Compression;
use flate2::bufread::GzDecoder;
use flate2::write::GzEncoder;
use serde::ser::{Serialize, Serializer};

use crate::config::replace_file;
use crate::log;

const DATA: &str = "jsonl.gz";
const INDEX: &str = "idx";
const MAGIC: &[u8; 8] = b"KANSHIH1";
const ENTRY: usize = 12;
/// How every compressed block starts.
const BLOCK: &[u8] = &[0x1f, 0x8b, 8, 0, 0, 0, 0, 0];

/// What a crash can cost, in seconds.
const FLUSH_EVERY: i64 = 300;
/// Records that could not be written are kept for the next try, up to here.
const MAX_PENDING: usize = 4 << 20;

/// A record dated further ahead of the clock than this is refused. A machine
/// without a battery for its clock can start years off, and since records are
/// in order one of those would hide every real one after it.
const MAX_AHEAD: i64 = 300;

/// Nothing is deleted before this long after the start. By then a clock that
/// started years ahead has been put right, if anything ever does; going by it
/// before would take all of the history for too old.
const SETTLED: Duration = Duration::from_secs(3600);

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

/// One file of records, by the times of its first and its last. Two can cover
/// the same time, after the clock was ahead for a while.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Segment {
    start: i64,
    end: i64,
}

/// A record that is not on disk yet.
struct Pending {
    point: Point,
    line: Vec<u8>,
}

pub struct Store {
    dir: PathBuf,
    keep: i64,
    /// In the order they start in.
    segments: Vec<Segment>,
    /// When the one this process adds to starts.
    own: Option<i64>,
    pending: Vec<Pending>,
    pending_size: usize,
    /// The newest record there is. Nothing dated after it is shown, which is
    /// what keeps records from the future out of the way until it is their
    /// time.
    last: i64,
    refused: bool,
    /// When things may be deleted from.
    settled: Instant,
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
        let mut starts: Vec<i64> =
            names.filter_map(|n| n.strip_suffix(DATA)?.strip_suffix('.')?.parse().ok()).collect();
        starts.sort_unstable();
        let mut s = Store {
            dir: dir.to_path_buf(),
            keep: keep(days),
            segments: starts.iter().map(|&start| Segment { start, end: start }).collect(),
            own: None,
            pending: Vec::new(),
            pending_size: 0,
            last: 0,
            refused: false,
            settled: Instant::now() + SETTLED,
        };
        let limit = now + MAX_AHEAD;
        let known = s.segments.partition_point(|s| s.start <= limit);
        if known < s.segments.len() {
            let n = s.segments.len() - known;
            log!("history: {n} files are dated in the future; was the clock wrong when they were written?");
        }
        for i in 0..s.segments.len() {
            let start = s.segments[i].start;
            // A crash or a power cut hits the file that was being written, or
            // at midnight the one before, and may have cost its index the last
            // of the records, or left in it some that were lost. With the clock
            // in the past those are the very last ones.
            let doubtful = i < known && i + 2 >= known || i + 2 >= s.segments.len();
            let mut end = s.end(start).filter(|_| !doubtful || s.is_whole(start));
            if end.is_none() {
                if let Err(e) = s.rebuild_index(start) {
                    log!("history: {}: {e}", s.path(start, DATA).display());
                }
                end = s.end(start);
            }
            s.segments[i].end = end.unwrap_or(start);
        }
        s.last = s.before(limit).unwrap_or(0);
        Ok(s)
    }

    pub fn set_days(&mut self, days: f64, now: i64) {
        self.keep = keep(days);
        self.prune(now);
    }

    fn path(&self, start: i64, ext: &str) -> PathBuf {
        self.dir.join(format!("{start}.{ext}"))
    }

    /// Deletes what is too old. A file goes once the one after it starts before
    /// the cutoff too, so one that has anything left in it is kept whole.
    fn prune(&mut self, now: i64) {
        if Instant::now() < self.settled {
            return;
        }
        let cutoff = now - self.keep;
        let next = self.segments.iter().skip(1);
        // The clock may have been ahead for a while: then the next one is from
        // the middle of this one, or this one ends in the future.
        let old = |s: &Segment| s.end < cutoff || s.end > now + MAX_AHEAD;
        let gone = self.segments.iter().zip(next).filter(|(s, next)| next.start <= cutoff && old(s));
        let gone: Vec<i64> = gone.map(|(s, _)| s.start).collect();
        self.segments.retain(|s| !gone.contains(&s.start));
        for start in gone {
            for ext in [DATA, INDEX] {
                match fs::remove_file(self.path(start, ext)) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => log!("history: {e}"),
                    _ => {}
                }
            }
        }
    }

    /// Adds a record. One that is not after the last, because the clock was
    /// set back a little, is dropped, and so is one from the future.
    pub fn add(&mut self, t: i64, clock: i64, cpu: f64, mem: f64, reading: &[u8]) -> io::Result<()> {
        if t > clock + MAX_AHEAD {
            if !self.refused {
                self.refused = true;
                log!("history: not recording what is {} s ahead of the clock", t - clock);
            }
            return Ok(());
        }
        if t < self.last - MAX_AHEAD {
            // The clock was ahead, and has been put right. Waiting for it to
            // get there again could take years.
            log!("history: the clock was set back {} s", self.last - t);
            if let Err(e) = self.flush() {
                log!("history: {e}");
            }
            (self.pending, self.pending_size, self.own) = (Vec::new(), 0, None);
            self.last = self.before(t - 1).unwrap_or(0);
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

        let own = self.own.filter(|s| s / DAY == first / DAY);
        let mut start = own.unwrap_or(first);
        while own.is_none()
            && let Err(e) = File::create_new(self.path(start, DATA))
        {
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(e);
            }
            start -= 1; // the clock has been here before
        }
        let (data, index) = (self.path(start, DATA), self.path(start, INDEX));
        // A size that cannot be told is not nothing.
        let size = |p: &Path| own.map_or(Ok(0), |_| fs::metadata(p).map(|m| m.len()));
        let (block, entries) = match (size(&data), size(&index)) {
            (Ok(b), Ok(e)) => (b, e),
            (Err(e), _) | (_, Err(e)) => {
                self.own = None; // the next try starts another file
                return Err(e);
            }
        };
        let append = |to: &Path, what: &[u8]| match own {
            Some(_) => OpenOptions::new().append(true).open(to)?.write_all(what),
            None => fs::write(to, what),
        };
        let mut lines = if own.is_none() { MAGIC.to_vec() } else { Vec::new() };
        lines.extend(self.pending.iter().flat_map(|p| encode(&Entry { point: p.point, block: block as u32 })));
        if let Err(e) = append(&data, &packed).and_then(|()| append(&index, &lines)) {
            // Half a block or half an index must not stay, on a disk that is
            // full least of all: the same records are written again later.
            let undo = |p: &Path, size: u64| match own {
                Some(_) => OpenOptions::new().write(true).open(p)?.set_len(size),
                None => fs::remove_file(p),
            };
            if undo(&data, block).and(undo(&index, entries)).is_err() {
                self.own = None; // the next try starts another file
            }
            return Err(e);
        }
        let end = self.pending.last().map_or(first, |p| p.point.t);
        let at = self.segments.partition_point(|s| s.start < start);
        if own.is_some() {
            self.segments[at].end = end;
        } else {
            self.segments.insert(at, Segment { start, end });
            self.own = Some(start);
        }
        self.prune(end);
        Ok(())
    }

    /// The time of the last record in a file's index, or None when the index
    /// is no good.
    fn end(&self, start: i64) -> Option<i64> {
        let mut f = File::open(self.path(start, INDEX)).ok()?;
        let mut magic = [0; MAGIC.len()];
        f.read_exact(&mut magic).ok()?;
        let size = f.metadata().ok()?.len() - MAGIC.len() as u64;
        if magic != *MAGIC || !size.is_multiple_of(ENTRY as u64) {
            return None;
        }
        let mut last = [0; ENTRY];
        f.seek(SeekFrom::End(-(ENTRY as i64))).ok()?;
        f.read_exact(&mut last).ok()?;
        Some(decode(&last).point.t).filter(|t| *t >= start)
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

    /// Whether an index has the last of the records in its file and none that
    /// are not. That takes reading its last block and no more.
    fn is_whole(&self, start: i64) -> bool {
        let raw = fs::read(self.path(start, INDEX)).unwrap_or_default();
        let last = raw.last_chunk().map(|e| decode(e).block);
        let tail = last.and_then(|block| {
            let mut f = File::open(self.path(start, DATA)).ok()?;
            f.seek(SeekFrom::Start(block.into())).ok()?;
            let mut left = Vec::new();
            f.read_to_end(&mut left).ok()?;
            Some(index_of(&left, block))
        });
        tail.is_some_and(|t| !t.is_empty() && raw.ends_with(&t))
    }

    fn rebuild_index(&self, start: i64) -> io::Result<()> {
        let mut out = MAGIC.to_vec();
        out.extend(index_of(&fs::read(self.path(start, DATA))?, 0));
        replace_file(&self.path(start, INDEX), &out)
    }

    /// The files that may have a record in [from, to], in order.
    fn between(&self, from: i64, to: i64) -> impl Iterator<Item = i64> {
        self.segments.iter().filter(move |s| s.start <= to && s.end >= from).map(|s| s.start)
    }

    /// The first and the last record there are.
    pub fn span(&self) -> Option<(i64, i64)> {
        let first = self.after(self.last - self.keep)?;
        Some((first, self.last))
    }

    /// The records in [from, to]. Of more than `n` the range is cut into that
    /// many parts and each keeps its highest CPU and RAM, because a spike is
    /// what a timeline has to show and averaging would sand it off. Parts with
    /// nothing in them are left out, so a gap stays a gap.
    pub fn series(&self, from: i64, to: i64, n: usize) -> Vec<Point> {
        if from > to || n == 0 {
            return Vec::new();
        }
        let (from, to_there) = (from.max(self.last - self.keep), to.min(self.last));
        let stored = self.between(from, to_there).flat_map(|s| self.entries(s)).map(|e| e.point);
        let all = stored.chain(self.pending.iter().map(|p| p.point));
        let mut points: Vec<Point> = all.filter(|p| p.t >= from && p.t <= to_there).collect();
        // Where two files cover the same time.
        points.sort_by_key(|p| p.t);
        points.dedup_by_key(|p| p.t);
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
        let found = match dir {
            -1 => self.before(t.saturating_sub(1))?,
            1 => self.after(t.saturating_add(1))?,
            _ => match (self.before(t), self.after(t)) {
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

    /// The last record up to `limit`.
    fn before(&self, limit: i64) -> Option<i64> {
        let limit = if self.last > 0 { limit.min(self.last) } else { limit };
        let mut best = self.pending.iter().rev().map(|p| p.point.t).find(|t| *t <= limit);
        for s in self.segments.iter().rev().filter(|s| s.start <= limit) {
            if best.is_none_or(|b| s.end > b) {
                best = best.max(self.entries(s.start).iter().rev().map(|e| e.point.t).find(|t| *t <= limit));
            }
        }
        best
    }

    /// The first record from `limit` on.
    fn after(&self, limit: i64) -> Option<i64> {
        let mut best = self.pending.iter().map(|p| p.point.t).find(|t| *t >= limit);
        for s in self.segments.iter().filter(|s| s.end >= limit) {
            if s.start <= best.unwrap_or(self.last) {
                let first = self.entries(s.start).iter().map(|e| e.point.t).find(|t| *t >= limit && *t <= self.last);
                best = [best, first].into_iter().flatten().min();
            }
        }
        best
    }

    fn read(&self, t: i64) -> Option<Vec<u8>> {
        if let Some(p) = self.pending.iter().find(|p| p.point.t == t) {
            return parse(&p.line).map(|(_, reading)| reading.to_vec());
        }
        // Of two the one from when the clock was right, which started first.
        let (start, entry) = self.between(t, t).find_map(|s| {
            let entry = self.entries(s).into_iter().find(|e| e.point.t == t)?;
            Some((s, entry))
        })?;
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

fn keep(days: f64) -> i64 {
    (days * DAY as f64) as i64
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

/// The entries of what is in a file from the block at `from` on.
fn index_of(raw: &[u8], from: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut block = 0;
    while block < raw.len() {
        let mut unpacked = BufReader::new(GzDecoder::new(&raw[block..]));
        let mut line = Vec::new();
        while let Ok(1..) = unpacked.read_until(b'\n', &mut line) {
            if let Some((point, _)) = parse(&line) {
                out.extend(encode(&Entry { point, block: from + block as u32 }));
            }
            line.clear();
        }
        let mut left = unpacked.into_inner();
        block = if left.read(&mut [0]).is_ok() {
            raw.len() - left.into_inner().len()
        } else {
            // Cut short by a crash, and then there is nothing after it, or
            // damaged, and then the next block is still good.
            let next = raw[block + 1..].windows(BLOCK.len()).position(|w| w == BLOCK);
            next.map_or(raw.len(), |n| block + 1 + n)
        };
    }
    out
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
        s.settled = Instant::now();
        for d in (0..10).rev() {
            (0..12).for_each(|i| add(&mut s, NOW - d * DAY + i * 30 - 400, d));
        }
        drop(s);
        assert_eq!(files(&dir), 2 * 4);
        let mut s = open(&dir, 3.0);
        let first = s.span().unwrap().0;
        assert!(first >= NOW - 3 * DAY - 400 && times(&s)[0] >= first);
        s.set_days(1.0, NOW);
        assert_eq!(files(&dir), 2 * 4, "not so soon after the start");
        s.settled = Instant::now();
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
    #[test]
    fn a_write_that_fails_half_way_is_made_good() {
        let dir = TempDir::new();
        let mut s = open(&dir, 7.0);
        let base = NOW - 7200;
        // A folder in its place stands in for an index there is no room for.
        // The first time the files are new, the second time there is something
        // in them already.
        let index = dir.path().join(format!("{base}.{INDEX}"));
        let away = dir.path().join("away");
        fs::create_dir(&index).unwrap();
        let mut failed = 0;
        for i in 0..80 {
            if i == 15 {
                fs::remove_dir(&index).unwrap();
            }
            if i == 35 {
                fs::rename(&index, &away).unwrap();
                fs::create_dir(&index).unwrap();
            }
            if i == 50 {
                fs::remove_dir(&index).unwrap();
                fs::rename(&away, &index).unwrap();
            }
            failed += usize::from(s.add(base + i * 30, NOW, 1.0, 1.0, &reading(i)).is_err());
        }
        assert!((2..20).contains(&failed), "{failed} failures");
        drop(s);
        let all: Vec<i64> = (0..80).map(|i| base + i * 30).collect();
        let s = open(&dir, 7.0);
        assert_eq!(times(&s), all);
        (0..80).for_each(|i| assert_eq!(s.at(base + i * 30, 0).unwrap().1, reading(i), "{i}"));
        // And nothing is in the files twice.
        for e in fs::read_dir(dir.path()).unwrap().flatten().filter(|e| e.path().extension().unwrap() == INDEX) {
            fs::remove_file(e.path()).unwrap();
        }
        assert_eq!(times(&open(&dir, 7.0)), all);
    }

    #[test]
    fn an_index_cut_short_hides_nothing() {
        let base = NOW - 7200;
        let index = |dir: &TempDir| dir.path().join(format!("{base}.{INDEX}"));
        // What a power cut can leave: nothing at all, zeros, half an entry, or
        // an index from before the last block.
        let damage: [fn(&mut Vec<u8>); 5] = [
            Vec::clear,
            |b| b.fill(0),
            |b| b.truncate(5),
            |b| b.truncate(b.len() - 5),
            |b| b.truncate(MAGIC.len() + 11 * ENTRY),
        ];
        for (n, damage) in damage.iter().enumerate() {
            let dir = TempDir::new();
            let mut s = open(&dir, 7.0);
            (0..40).for_each(|i| add(&mut s, base + i * 30, i));
            drop(s);
            let mut raw = fs::read(index(&dir)).unwrap();
            damage(&mut raw);
            fs::write(index(&dir), raw).unwrap();
            let s = open(&dir, 7.0);
            assert_eq!(times(&s).len(), 40, "damage {n}");
            assert_eq!(s.at(base + 39 * 30, 0).unwrap().1, reading(39));
        }
        // The other way round: the index was written and the records were not.
        let dir = TempDir::new();
        let mut s = open(&dir, 7.0);
        (0..40).for_each(|i| add(&mut s, base + i * 30, i));
        drop(s);
        let data = dir.path().join(format!("{base}.{DATA}"));
        let raw = fs::read(&data).unwrap();
        fs::write(&data, &raw[..raw.len() / 2]).unwrap();
        let s = open(&dir, 7.0);
        let last = *times(&s).last().unwrap();
        assert!(last > base && last < base + 39 * 30);
        assert_eq!(s.at(NOW, 0).unwrap().0, last, "the last there is, not the last there was");
    }

    #[test]
    fn a_clock_that_starts_wrong_deletes_and_hides_nothing() {
        let dir = TempDir::new();
        let mut s = open(&dir, 30.0);
        let base = NOW - 20 * DAY;
        (0..20 * 24).for_each(|i| add(&mut s, base + i * 3600, i));
        drop(s);
        let before = files(&dir);
        // A year ahead, until the time comes in over the network.
        let mut s = Store::open(dir.path(), 30.0, NOW + 365 * DAY).unwrap();
        (0..20).for_each(|i| s.add(NOW + 365 * DAY + i * 30, NOW + 365 * DAY, 1.0, 1.0, b"{}").unwrap());
        add(&mut s, NOW, 7);
        assert_eq!((times(&s).len(), s.span()), (20 * 24 + 1, Some((base, NOW))));
        drop(s);
        assert!(files(&dir) > before);

        // Or in 1970, right after a power cut that cost the last index a block.
        let last = fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.path());
        let last = last.filter(|p| p.extension().unwrap() == INDEX).max().unwrap();
        let raw = fs::read(&last).unwrap();
        fs::write(&last, &raw[..raw.len() - 9 * ENTRY]).unwrap();
        drop(Store::open(dir.path(), 30.0, 100).unwrap());
        assert_eq!(fs::read(&last).unwrap(), raw);
    }

    #[test]
    fn a_file_from_when_the_clock_was_ahead_takes_no_other_with_it() {
        let dir = TempDir::new();
        let day = NOW - NOW % DAY;
        let mut s = Store::open(dir.path(), 1.0, day).unwrap();
        s.settled = Instant::now();
        // Two hours ahead for a while in the morning, then right for the rest
        // of the day.
        let at = |s: &mut Store, t: i64| s.add(t, t, 1.0, 1.0, b"{}").unwrap();
        (0..12).for_each(|i| at(&mut s, day + 36_000 + i * 30));
        (0..160).for_each(|i| at(&mut s, day + 29_000 + i * 300));
        (0..12).for_each(|i| at(&mut s, day + DAY + 40_000 + i * 30));
        assert!(times(&s).contains(&(day + 76_700)), "it is not a day old yet");
        // Not for ever, though.
        (0..12).for_each(|i| at(&mut s, day + 3 * DAY + i * 30));
        assert_eq!(files(&dir), 2 * 2);
    }

    #[test]
    fn a_damaged_block_costs_no_more_than_itself() {
        let dir = TempDir::new();
        let base = NOW - 7200;
        let mut s = open(&dir, 7.0);
        (0..40).for_each(|i| add(&mut s, base + i * 30, i));
        drop(s);
        let (data, index) = (dir.path().join(format!("{base}.{DATA}")), dir.path().join(format!("{base}.{INDEX}")));
        let second = decode(&fs::read(&index).unwrap()[MAGIC.len() + 11 * ENTRY..][..ENTRY].try_into().unwrap()).block;
        let mut raw = fs::read(&data).unwrap();
        raw[second as usize + BLOCK.len() + 8..][..40].fill(0xff);
        fs::write(&data, raw).unwrap();
        fs::remove_file(index).unwrap();
        let s = open(&dir, 7.0);
        assert!((29..40).contains(&times(&s).len()), "{:?}", times(&s));
        for i in [0, 10, 22, 39] {
            assert_eq!(s.at(base + i * 30, 0).unwrap().1, reading(i));
        }
    }

    #[test]
    fn a_clock_that_was_ahead_does_not_stop_the_recording() {
        let dir = TempDir::new();
        let base = NOW - NOW % DAY;
        let mut s = Store::open(dir.path(), 7.0, base).unwrap();
        let at = |s: &mut Store, t: i64, n: i64| s.add(t, t, 1.0, 1.0, &reading(n)).unwrap();
        // It starts two hours ahead, until the time comes in over the network.
        (0..20).for_each(|i| at(&mut s, base + 7200 + i * 30, 900));
        (0..400).for_each(|i| at(&mut s, base + i * 30, i));
        let end = base + 399 * 30;
        for restarted in [false, true] {
            if restarted {
                drop(s);
                s = Store::open(dir.path(), 7.0, end).unwrap();
            }
            // All of the real ones, and of the others only what is not in
            // their place.
            let got = times(&s);
            assert!(got.is_sorted_by(|a, b| a < b));
            assert_eq!((got.len(), s.span()), (400, Some((base, end))), "restarted: {restarted}");
            for i in [0, 100, 239, 245, 262, 300, 399] {
                let want = |n: i64| Some((base + n * 30, reading(n)));
                assert_eq!(s.at(base + i * 30, 0), want(i), "restarted: {restarted}");
                if i > 0 {
                    assert_eq!(s.at(base + i * 30, -1), want(i - 1));
                }
            }
        }
    }
}
