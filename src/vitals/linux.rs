use std::collections::HashSet;
use std::fs::{self, File};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{CpuTimes, DEVICES_EVERY, MIN_DT, Memory, Pressure, Swap, memory_figures, percent, round1};
use crate::sys::since_boot;

/// Linux counts blocks in 512-byte sectors whatever the device's own geometry.
const SECTOR: u64 = 512;

/// How long to leave pressure alone after a kernel without it (or booted with
/// psi=0) has said no.
const PRESSURE_RETRY: Duration = Duration::from_secs(300);
/// The same for a machine with no temperature sensor.
const SENSOR_RETRY: Duration = Duration::from_secs(300);

/// Everything kept between ticks.
///
/// The files stay open and are read again from the start, which makes the
/// kernel generate them anew: no open and close per tick, and one buffer for
/// all of them.
pub struct Sys {
    buf: Vec<u8>,
    stat: ProcFile,
    meminfo: ProcFile,
    netdev: ProcFile,
    diskstats: ProcFile,
    loadavg: ProcFile,

    /// Physical adapters; None means "all but lo".
    adapters: Option<HashSet<Vec<u8>>>,
    disks: HashSet<Vec<u8>>,
    devices_at: Option<Instant>,

    sensor: Option<ProcFile>,
    sensor_at: Option<Instant>,

    pressure: [ProcFile; 3],
    pressure_prev: Option<(Instant, [u64; 5])>,
    pressure_held: Option<Pressure>,
    pressure_retry: Option<Instant>,
}

struct ProcFile {
    path: PathBuf,
    file: Option<File>,
}

impl ProcFile {
    fn new(path: impl Into<PathBuf>) -> ProcFile {
        ProcFile { path: path.into(), file: None }
    }

    fn read<'a>(&mut self, buf: &'a mut Vec<u8>) -> Option<&'a [u8]> {
        loop {
            if self.file.is_none() {
                self.file = File::open(&self.path).ok();
            }
            match self.file.as_ref()?.read_at(buf, 0) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.file = None;
                    return None;
                }
                // /proc/stat grows with the core count; a full buffer means
                // the file may have been cut short.
                Ok(n) if n == buf.len() => buf.resize(2 * n, 0),
                Ok(n) => return Some(&buf[..n]),
            }
        }
    }
}

impl Sys {
    pub fn new() -> Sys {
        Self::with_pressure_from(Path::new("/proc/pressure"))
    }

    fn with_pressure_from(dir: &Path) -> Sys {
        Sys {
            buf: vec![0; 16 * 1024],
            stat: ProcFile::new("/proc/stat"),
            meminfo: ProcFile::new("/proc/meminfo"),
            netdev: ProcFile::new("/proc/net/dev"),
            diskstats: ProcFile::new("/proc/diskstats"),
            loadavg: ProcFile::new("/proc/loadavg"),
            adapters: None,
            disks: HashSet::new(),
            devices_at: None,
            sensor: None,
            sensor_at: None,
            pressure: ["cpu", "io", "memory"].map(|f| ProcFile::new(dir.join(f))),
            pressure_prev: None,
            pressure_held: None,
            pressure_retry: None,
        }
    }

    /// Per-core counters out of /proc/stat.
    pub fn cpu(&mut self) -> Vec<CpuTimes> {
        let mut out = Vec::new();
        for line in lines(self.stat.read(&mut self.buf).unwrap_or_default()) {
            // They come first, before the long interrupt line.
            let Some(rest) = line.strip_prefix(b"cpu") else { break };
            if rest.first() == Some(&b' ') {
                continue; // the total; the per-core lines are averaged instead
            }
            // user nice system idle iowait irq softirq steal. Guest time is
            // already in user. Time spent waiting for a disk is left out
            // altogether: the core is idle then, and counting it as time it
            // could have worked makes a busy disk look like a busy processor.
            let mut n = [0u64; 8];
            for (slot, f) in n.iter_mut().zip(fields(rest).skip(1)) {
                *slot = number(f);
            }
            let busy = n[0] + n[1] + n[2] + n[5] + n[6] + n[7];
            out.push(CpuTimes { busy, total: busy + n[3] });
        }
        out
    }

    pub fn memory(&mut self) -> (Memory, Swap) {
        let (mut total, mut free, mut cached, mut swap, mut swap_free) = (0, 0, 0, 0, 0);
        let mut available = None;
        for line in lines(self.meminfo.read(&mut self.buf).unwrap_or_default()) {
            let Some(colon) = line.iter().position(|b| *b == b':') else { continue };
            // Every value used here is in kB.
            let v = number(line[colon + 1..].trim_ascii_start()) * 1024;
            match &line[..colon] {
                b"MemTotal" => total = v,
                b"MemFree" => free = v,
                b"MemAvailable" => available = Some(v),
                // `free` counts reclaimable slab as cache, and so does htop.
                b"Buffers" | b"Cached" | b"SReclaimable" => cached += v,
                b"SwapTotal" => swap = v,
                b"SwapFree" => swap_free = v,
                _ => {}
            }
        }
        let used = swap - swap_free.min(swap);
        (
            // The fallback is for kernels before 3.14.
            memory_figures(total, available.unwrap_or(free + cached), cached),
            Swap { total: swap, used, percent: percent(used, swap) },
        )
    }

    /// Looks again at which adapters and disks are physical.
    ///
    /// Summing every line of /proc/net/dev counts a container's traffic up to
    /// three times — on its veth, on the Docker bridge, and on the real
    /// adapter — plus all loopback chatter. Summing every line of
    /// /proc/diskstats counts an LVM or dm-crypt volume again on the disk
    /// underneath. Only what sysfs ties to a device crosses the wire or hits
    /// the platter.
    fn find_devices(&mut self) {
        if self.devices_at.is_some_and(|t| t.elapsed() < DEVICES_EVERY) {
            return;
        }
        self.devices_at = Some(Instant::now());
        self.adapters = with_device("/sys/class/net");
        self.disks = with_device("/sys/block").unwrap_or_else(|| {
            // No sysfs. Where a disk has partitions they are counted, where it
            // has none the disk itself is.
            let raw = fs::read_to_string("/proc/partitions").unwrap_or_default();
            let names = raw.lines().filter_map(|l| l.split_whitespace().nth(3)).filter(|n| *n != "name").collect();
            without_partitioned(names).into_iter().map(|n| n.as_bytes().to_vec()).collect()
        });
    }

    /// Bytes received and sent by the physical adapters since boot.
    pub fn network(&mut self) -> Option<[u64; 2]> {
        self.find_devices();
        let mut sum = [0, 0];
        for line in lines(self.netdev.read(&mut self.buf)?) {
            let Some(colon) = line.iter().position(|b| *b == b':') else { continue };
            let name = line[..colon].trim_ascii();
            let wanted = self.adapters.as_ref().map_or(name != b"lo", |a| a.contains(name));
            if let (true, Some((rx, tx))) = (wanted, traffic(&line[colon + 1..])) {
                sum[0] += rx;
                sum[1] += tx;
            }
        }
        Some(sum)
    }

    /// Bytes read from and written to the physical disks since boot.
    pub fn disk(&mut self) -> Option<[u64; 2]> {
        self.find_devices();
        let mut sum = [0, 0];
        for line in lines(self.diskstats.read(&mut self.buf)?) {
            // The line has grown over the years; the first ten fields never
            // moved.
            let mut f = fields(line).skip(2);
            if !f.next().is_some_and(|name| self.disks.contains(name)) {
                continue;
            }
            let (read, written) = (f.nth(2), f.nth(3));
            if let (Some(read), Some(written)) = (read, written) {
                sum[0] += number(read) * SECTOR;
                sum[1] += number(written) * SECTOR;
            }
        }
        Some(sum)
    }

    pub fn load(&mut self) -> Option<[f64; 3]> {
        let raw = std::str::from_utf8(self.loadavg.read(&mut self.buf)?).ok()?;
        let mut f = raw.split(' ').map(|v| v.parse::<f64>().ok());
        Some([f.next()??, f.next()??, f.next()??])
    }

    /// Reads the one sensor chosen by find_sensor. Finding it means dozens of
    /// directory reads, so it happens once, and again only if it stops
    /// answering.
    pub fn temperature(&mut self) -> Option<f64> {
        if self.sensor.is_none() {
            if self.sensor_at.is_some_and(|t| t.elapsed() < SENSOR_RETRY) {
                return None;
            }
            self.sensor_at = Some(Instant::now());
            self.sensor = find_sensor().map(ProcFile::new);
        }
        match self.sensor.as_mut()?.read(&mut self.buf).map(number) {
            Some(v) if v > 0 => Some(round1(v as f64 / 1000.0)),
            _ => {
                self.sensor = None;
                None
            }
        }
    }

    /// From the kernel's own count rather than /proc/uptime, which some
    /// container runtimes replace with the container's own age, or the time of
    /// boot, which moves when the clock is set.
    pub fn uptime(&self) -> u64 {
        since_boot().as_secs()
    }

    /// How much of the time since the last call work sat waiting.
    ///
    /// The files' avg10 figures are the kernel's own moving average over a
    /// window that matches nothing else on the page, so the totals are
    /// compared over the tick instead, like every other rate.
    pub fn pressure(&mut self, now: Instant) -> Option<Pressure> {
        if self.pressure_retry.is_some_and(|t| now < t) {
            return None;
        }
        // cpu some, io some, io full, memory some, memory full: microseconds
        // spent stalled since boot.
        let mut cur = [0u64; 5];
        let [cpu, io, mem] = &mut self.pressure;
        let parsed = (|| {
            (cur[0], _) = parse_pressure(cpu.read(&mut self.buf)?)?;
            (cur[1], cur[2]) = parse_pressure(io.read(&mut self.buf)?)?;
            (cur[3], cur[4]) = parse_pressure(mem.read(&mut self.buf)?)?;
            Some(())
        })();
        if parsed.is_none() {
            self.pressure.iter_mut().for_each(|f| f.file = None);
            (self.pressure_prev, self.pressure_held) = (None, None);
            self.pressure_retry = Some(now + PRESSURE_RETRY);
            return None;
        }
        let Some((then, prev)) = self.pressure_prev else {
            self.pressure_prev = Some((now, cur));
            return None;
        };
        let dt = now.saturating_duration_since(then);
        if dt >= MIN_DT {
            let share =
                |i: usize| round1((cur[i].saturating_sub(prev[i]) as f64 / dt.as_micros() as f64 * 100.0).min(100.0));
            self.pressure_held =
                Some(Pressure { cpu: share(0), io: share(1), io_full: share(2), mem: share(3), mem_full: share(4) });
            self.pressure_prev = Some((now, cur));
        }
        self.pressure_held
    }
}

/* ── devices and sensors ────────────────────────────────────────────────── */

/// The entries of a sysfs class directory that are backed by hardware: they
/// have a "device" link.
fn with_device(dir: &str) -> Option<HashSet<Vec<u8>>> {
    let found: HashSet<Vec<u8>> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().join("device").exists())
        .map(|e| e.file_name().into_encoded_bytes())
        .collect();
    (!found.is_empty()).then_some(found)
}

/// Every name that is not a disk with partitions listed: counting both would
/// double every byte.
fn without_partitioned(names: Vec<&str>) -> Vec<&str> {
    names.iter().copied().filter(|disk| !names.iter().any(|n| is_partition_of(n, disk))).collect()
}

/// sda1 is a partition of sda, and nvme0n1p1 of nvme0n1. A disk whose name
/// ends in a digit puts a "p" before the number, which is also what keeps
/// dm-10 from passing for a partition of dm-1.
fn is_partition_of(part: &str, disk: &str) -> bool {
    let Some(mut num) = part.strip_prefix(disk) else { return false };
    if disk.ends_with(|c: char| c.is_ascii_digit()) {
        let Some(n) = num.strip_prefix('p') else { return false };
        num = n;
    }
    !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit())
}

/// The chips that actually mean "the processor", most specific first. Anything
/// else is a last resort.
const PROCESSOR_SENSORS: [&str; 5] = ["coretemp", "k10temp", "cpu_thermal", "acpitz", "zenpower"];

fn find_sensor() -> Option<PathBuf> {
    let mut found = hwmon_sensors();
    let best = PROCESSOR_SENSORS.iter().find_map(|want| found.iter().position(|(name, _)| name == want));
    (!found.is_empty()).then(|| found.swap_remove(best.unwrap_or(0)).1)
}

fn hwmon_sensors() -> Vec<(String, PathBuf)> {
    let text = |p: PathBuf| fs::read_to_string(p).unwrap_or_default().trim().to_string();
    let answers = |p: &PathBuf| !matches!(text(p.clone()).as_str(), "" | "0");
    let sorted = |dir: &Path| {
        let mut v: Vec<PathBuf> = fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
        v.sort();
        v
    };
    let mut out = Vec::new();
    for dir in sorted(Path::new("/sys/class/hwmon")) {
        let mut name = text(dir.join("name"));
        if name.is_empty() {
            name = text(dir.join("device/name")); // kernels before 3.15
        }
        // temp1 is the package on every driver that has one, so the first
        // input wins.
        let input = sorted(&dir).into_iter().find(|p| {
            let f = p.file_name().unwrap_or_default().to_string_lossy();
            f.starts_with("temp") && f.ends_with("_input") && answers(p)
        });
        out.extend(input.map(|p| (name, p)));
    }
    // Boards with no hwmon driver still have a thermal zone, and on ARM ones
    // that is the only place a CPU temperature appears at all.
    for dir in sorted(Path::new("/sys/class/thermal")) {
        let temp = dir.join("temp");
        if dir.to_string_lossy().contains("thermal_zone") && answers(&temp) {
            out.push((text(dir.join("type")), temp));
        }
    }
    out
}

/* ── parsing without allocating ─────────────────────────────────────────── */

pub fn lines(b: &[u8]) -> impl Iterator<Item = &[u8]> {
    b.split(|c| *c == b'\n')
}

pub fn fields(b: &[u8]) -> impl Iterator<Item = &[u8]> {
    b.split(|c| *c == b' ' || *c == b'\t').filter(|f| !f.is_empty())
}

/// The leading digits.
pub fn number(b: &[u8]) -> u64 {
    b.iter().take_while(|c| c.is_ascii_digit()).fold(0u64, |n, c| n.wrapping_mul(10).wrapping_add((c - b'0') as u64))
}

/// Bytes received and sent, from what follows the name on a /proc/net/dev line.
pub fn traffic(counters: &[u8]) -> Option<(u64, u64)> {
    let mut f = fields(counters);
    Some((number(f.next()?), number(f.nth(7)?)))
}

/// Picks the total= counters out of
///
///     some avg10=0.00 avg60=0.00 avg300=0.00 total=12345
///     full avg10=0.00 avg60=0.00 avg300=0.00 total=678
///
/// Older kernels have no "full" line for the CPU, which reads as zero.
pub fn parse_pressure(b: &[u8]) -> Option<(u64, u64)> {
    let (mut some, mut full) = (None, 0);
    for line in lines(b) {
        let Some(total) = fields(line).find_map(|f| f.strip_prefix(b"total=")) else { continue };
        match line.first() {
            Some(b's') => some = Some(number(total)),
            _ => full = number(total),
        }
    }
    Some((some?, full))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn parses_proc_text() {
        let f: Vec<_> = fields(b"  cpu0 10\t20  30 ").collect();
        assert_eq!(f, [&b"cpu0"[..], b"10", b"20", b"30"]);
        assert_eq!(number(b"1234 kB"), 1234);
        assert_eq!(traffic(b" 100 1 2 3 4 5 6 7 200 9"), Some((100, 200)));
        assert_eq!(traffic(b" 100 1 2"), None);
    }

    #[test]
    fn uptime_counts_from_when_the_machine_started() {
        let stat = fs::read("/proc/stat").unwrap();
        let boot = lines(&stat).find_map(|l| l.strip_prefix(b"btime ")).map(number).unwrap();
        let want = crate::vitals::unix_time() as u64 - boot;
        assert!(Sys::new().uptime().abs_diff(want) <= 2);
    }

    #[test]
    fn a_disk_gives_way_to_its_partitions() {
        let got = without_partitioned(vec![
            "sda",
            "sda1",
            "sda2",
            "sdb",
            "nvme0n1",
            "nvme0n1p1",
            "mmcblk0",
            "mmcblk0p1",
            "dm-1",
            "dm-10",
        ]);
        assert_eq!(got, ["sda1", "sda2", "sdb", "nvme0n1p1", "mmcblk0p1", "dm-1", "dm-10"]);
    }

    #[test]
    fn pressure_parses_with_and_without_a_full_line() {
        let both = b"some avg10=39.12 avg60=41.00 avg300=40.50 total=987654321\nfull avg10=0.04 avg60=0.01 avg300=0.00 total=4242\n";
        assert_eq!(parse_pressure(both), Some((987654321, 4242)));
        assert_eq!(parse_pressure(b"some avg10=0.00 avg60=0.00 avg300=0.00 total=77\n"), Some((77, 0)));
        assert_eq!(parse_pressure(b""), None);
    }

    #[test]
    fn pressure_is_measured_over_the_tick() {
        let dir = TempDir::new();
        let write = |cpu: u64, io: [u64; 2], mem: [u64; 2]| {
            for (name, some, full) in [("cpu", cpu, 0), ("io", io[0], io[1]), ("memory", mem[0], mem[1])] {
                let line = |kind, total| format!("{kind} avg10=1.00 avg60=0.50 avg300=0.10 total={total}\n");
                fs::write(dir.path().join(name), line("some", some) + &line("full", full)).unwrap();
            }
        };
        let mut s = Sys::with_pressure_from(dir.path());
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);

        write(1_000_000, [500_000, 100_000], [0, 0]);
        assert_eq!(s.pressure(at(0)), None, "only a baseline yet");
        write(1_390_000, [600_000, 150_000], [20_000, 5_000]);
        let want = Pressure { cpu: 39.0, io: 10.0, io_full: 5.0, mem: 2.0, mem_full: 0.5 };
        assert_eq!(s.pressure(at(1000)), Some(want));
        write(9_000_000, [9_000_000; 2], [9_000_000; 2]);
        assert_eq!(s.pressure(at(1100)), Some(want), "too soon to divide by");
        write(100, [100; 2], [100; 2]);
        assert_eq!(s.pressure(at(3000)), Some(Pressure::default()), "the kernel started its books over");
    }

    #[test]
    fn a_kernel_without_pressure_is_not_asked_every_tick() {
        let dir = TempDir::new();
        let mut s = Sys::with_pressure_from(dir.path());
        assert_eq!(s.pressure(Instant::now()), None);
        assert!(s.pressure_retry.is_some());
    }
}
