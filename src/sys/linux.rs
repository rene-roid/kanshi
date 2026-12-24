use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::mem::{size_of, zeroed};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use libc::{c_int, c_void};

use crate::access::Interface;

pub type Sock = RawFd;

pub fn sock(s: &impl AsRawFd) -> Sock {
    s.as_raw_fd()
}

fn check(r: c_int) -> io::Result<c_int> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

fn set<T>(fd: RawFd, level: c_int, name: c_int, value: T) -> io::Result<()> {
    let len = size_of::<T>() as libc::socklen_t;
    check(unsafe { libc::setsockopt(fd, level, name, &value as *const T as *const c_void, len) }).map(drop)
}

/// Opens a listening socket. The standard library offers no way to set
/// IPV6_V6ONLY, without which [::] would take the IPv4 port too.
pub fn listen(addr: SocketAddr) -> io::Result<TcpListener> {
    let family = if addr.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 };
    let fd = unsafe {
        let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        OwnedFd::from_raw_fd(check(libc::socket(family, kind, 0))?)
    };
    let raw = fd.as_raw_fd();
    // Restarting must not have to wait out the last connection's TIME_WAIT.
    set(raw, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1 as c_int)?;
    // Accepted connections inherit both. The first drops a phone that left
    // Wi-Fi without closing its stream, which would otherwise count as a
    // viewer for the ~15 minutes TCP takes to give up.
    let _ = set(raw, libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, 30_000 as c_int);
    let _ = set(raw, libc::IPPROTO_TCP, libc::TCP_NODELAY, 1 as c_int);
    match addr {
        SocketAddr::V4(a) => {
            let mut sa: libc::sockaddr_in = unsafe { zeroed() };
            sa.sin_family = libc::AF_INET as _;
            sa.sin_port = a.port().to_be();
            sa.sin_addr.s_addr = u32::from_ne_bytes(a.ip().octets());
            bind(raw, &sa)?;
        }
        SocketAddr::V6(a) => {
            set(raw, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, 1 as c_int)?;
            let mut sa: libc::sockaddr_in6 = unsafe { zeroed() };
            sa.sin6_family = libc::AF_INET6 as _;
            sa.sin6_port = a.port().to_be();
            sa.sin6_addr.s6_addr = a.ip().octets();
            bind(raw, &sa)?;
        }
    }
    check(unsafe { libc::listen(raw, 128) })?;
    Ok(TcpListener::from(fd))
}

fn bind<T>(fd: RawFd, addr: &T) -> io::Result<()> {
    check(unsafe { libc::bind(fd, addr as *const T as *const libc::sockaddr, size_of::<T>() as _) }).map(drop)
}

/// Sleeps until one of the sockets can be read or accepted from, and says
/// which can. None are when the time is up or a signal arrived.
pub fn poll(socks: &[Sock], timeout: Option<Duration>) -> io::Result<Vec<bool>> {
    let mut fds: Vec<libc::pollfd> =
        socks.iter().map(|fd| libc::pollfd { fd: *fd, events: libc::POLLIN, revents: 0 }).collect();
    // Rounded up: rounding down would spin through the last millisecond.
    let ms = timeout.map_or(-1, |t| t.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as c_int);
    match check(unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, ms) }) {
        Err(e) if e.kind() != io::ErrorKind::Interrupted => return Err(e),
        _ => {}
    }
    Ok(fds.iter().map(|f| f.revents != 0).collect())
}

/// Tells when an address is added to or removed from any interface.
pub struct AddressWatch(OwnedFd);

impl AddressWatch {
    pub fn new() -> Option<AddressWatch> {
        let kind = libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        let fd =
            unsafe { OwnedFd::from_raw_fd(check(libc::socket(libc::AF_NETLINK, kind, libc::NETLINK_ROUTE)).ok()?) };
        let mut sa: libc::sockaddr_nl = unsafe { zeroed() };
        sa.nl_family = libc::AF_NETLINK as _;
        sa.nl_groups = (libc::RTMGRP_IPV4_IFADDR | libc::RTMGRP_IPV6_IFADDR) as u32;
        bind(fd.as_raw_fd(), &sa).ok()?;
        Some(AddressWatch(fd))
    }

    pub fn sock(&self) -> Sock {
        self.0.as_raw_fd()
    }

    /// Throws away what arrived; that something did is all that matters.
    pub fn drain(&self) {
        let mut buf = [0u8; 8192];
        loop {
            let n = unsafe { libc::recv(self.0.as_raw_fd(), buf.as_mut_ptr() as *mut c_void, buf.len(), 0) };
            if n == 0 || (n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock) {
                return;
            }
        }
    }
}

/// The interfaces that are up and are not loopback.
pub fn interfaces() -> Vec<Interface> {
    let mut out: Vec<Interface> = Vec::new();
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut next = list;
        while let Some(i) = next.as_ref() {
            next = i.ifa_next;
            let up = i.ifa_flags & libc::IFF_UP as u32 != 0 && i.ifa_flags & libc::IFF_LOOPBACK as u32 == 0;
            let Some(addr) = i.ifa_addr.as_ref().filter(|_| up) else { continue };
            let ip = match addr.sa_family as c_int {
                libc::AF_INET => {
                    let a = &*(i.ifa_addr as *const libc::sockaddr_in);
                    IpAddr::V4(Ipv4Addr::from(a.sin_addr.s_addr.to_ne_bytes()))
                }
                libc::AF_INET6 => {
                    IpAddr::V6(Ipv6Addr::from((*(i.ifa_addr as *const libc::sockaddr_in6)).sin6_addr.s6_addr))
                }
                _ => continue,
            };
            let name = CStr::from_ptr(i.ifa_name).to_string_lossy();
            match out.iter_mut().find(|o| o.name == name) {
                Some(o) => o.addrs.push(ip),
                None => out.push(Interface { name: name.into_owned(), addrs: vec![ip] }),
            }
        }
        libc::freeifaddrs(list);
    }
    out
}

static ON_STOP: OnceLock<fn()> = OnceLock::new();

/// Calls `f` when asked to stop, by Ctrl+C or by `docker stop`. It runs inside
/// a signal handler, so it may do next to nothing.
pub fn on_stop(f: fn()) {
    extern "C" fn handler(_: c_int) {
        if let Some(f) = ON_STOP.get() {
            f();
        }
    }
    if ON_STOP.set(f).is_ok() {
        unsafe {
            let mut sa: libc::sigaction = zeroed();
            sa.sa_sigaction = handler as extern "C" fn(c_int) as usize;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        }
    }
}

/// Process-wide settings that make kanshi a better neighbour.
pub fn tune() {
    unsafe {
        // Walks can see folders others on the machine cannot, and what they are
        // called ends up in the files kanshi keeps.
        libc::umask(0o077);
        // Timers may fire up to 50 ms late, so the kernel can fold a wake-up
        // into one that was going to happen anyway. Threads inherit it.
        libc::prctl(libc::PR_SET_TIMERSLACK, 50_000_000 as libc::c_ulong, 0, 0, 0);
        // A walk holds one descriptor per level of folders, and shells
        // default to 1024.
        let mut lim: libc::rlimit = zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 && lim.rlim_cur < lim.rlim_max.min(65_536) {
            lim.rlim_cur = lim.rlim_max.min(65_536);
            libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
        }
    }
}

/// Puts the calling thread behind everything else on the machine, for CPU and
/// disk. `idle` goes further: it only gets the disk when nobody else wants it.
pub fn yield_to_others(idle: bool) {
    const IOPRIO_WHO_PROCESS: c_int = 1;
    const BEST_EFFORT: c_int = 2;
    const IDLE: c_int = 3;
    let class = if idle { IDLE << 13 } else { BEST_EFFORT << 13 | 7 };
    unsafe {
        // Zero is the calling thread, not the whole process, on Linux.
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, class);
    }
}

fn clock(id: libc::clockid_t) -> Duration {
    let mut t: libc::timespec = unsafe { zeroed() };
    unsafe { libc::clock_gettime(id, &mut t) };
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

/// CPU time the calling thread has used.
pub fn thread_cpu() -> Duration {
    clock(libc::CLOCK_THREAD_CPUTIME_ID)
}

/// How long the machine has been up, whatever its clock was set to meanwhile.
pub fn since_boot() -> Duration {
    clock(libc::CLOCK_BOOTTIME)
}

/// Asks the kernel to forget a file's cached pages. The index is read once a
/// pass, front to back, and must not push anything useful out of memory.
pub fn drop_cache(f: &File) {
    unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
}

/// Keeps a walk clear of the memory limit it runs under, a container's or a
/// systemd unit's.
///
/// The kernel remembers every file the walk looks at, and charges that to the
/// limit. Most of what ext4 then asks for, it asks for in a way that does not
/// allow those memories to be dropped (GFP_NOFS). So with the limit full of
/// them it throws out the disk blocks it has just read, only to read them
/// again, then pushes this process out to swap, and in the end kills it, with
/// all of the limit but a few megabytes in things nobody needs.
///
/// What a program asks for itself does allow it. So before it comes to that
/// this asks for half of what it does not have yet, which leaves the kernel to
/// make do with the other half, and gives it straight back.
pub struct Headroom {
    max: u64,
    current: File,
    stat: PathBuf,
    calls: u32,
    /// How many calls to let pass between two looks.
    every: u32,
}

/// Every call stands for a few dozen files, at about a kilobyte each.
const LOOK_EVERY: u32 = 8;
const PAGE: usize = 4096;
/// Pages that can be taken back at once, so there is always something to give.
const RESERVE: usize = 256;

impl Headroom {
    /// None when there is no limit. Nor is there with swap to go to, where what
    /// is asked for here would end up.
    pub fn new() -> Option<Headroom> {
        let raw = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        let own = raw.lines().find_map(|l| l.strip_prefix("0::"))?;
        let dir = Path::new("/sys/fs/cgroup").join(own.trim_start_matches('/'));
        let limit = |name| std::fs::read_to_string(dir.join(name)).ok()?.trim().parse::<u64>().ok();
        let swaps = std::fs::read_to_string("/proc/swaps").is_ok_and(|s| s.lines().count() > 1);
        if swaps && limit("memory.swap.max") != Some(0) {
            return None;
        }
        let current = File::open(dir.join("memory.current")).ok()?;
        Some(Headroom {
            max: limit("memory.max")?,
            current,
            stat: dir.join("memory.stat"),
            calls: 0,
            every: LOOK_EVERY,
        })
    }

    pub fn keep(&mut self) {
        self.calls += 1;
        if self.calls < self.every {
            return;
        }
        self.calls = 0;
        if self.short() {
            self.make();
            // When it is something else that takes up the room, asking over
            // and over would not help.
            self.every = if self.short() { (self.every * 2).min(512) } else { LOOK_EVERY };
        }
    }

    /// Room taken up by files kept in memory is as good as free, and those are
    /// lost when it is made, so it is left until there is little of either.
    fn short(&self) -> bool {
        let left = self.left();
        left < self.max / 4 && left + self.cached() < self.max / 3
    }

    fn left(&self) -> u64 {
        let mut buf = [0; 24];
        let n = self.current.read_at(&mut buf, 0).unwrap_or(0);
        let used = std::str::from_utf8(&buf[..n]).ok().and_then(|s| s.trim().parse().ok());
        used.map_or(self.max, |used: u64| self.max.saturating_sub(used))
    }

    /// Bytes of files kept in memory, which can be dropped at once.
    fn cached(&self) -> u64 {
        self.sum(&["active_file", "inactive_file"])
    }

    fn sum(&self, of: &[&str]) -> u64 {
        let raw = std::fs::read_to_string(&self.stat).unwrap_or_default();
        let lines = raw.lines().filter_map(|l| l.split_once(' ')).filter(|(name, _)| of.contains(name));
        lines.filter_map(|(_, n)| n.parse::<u64>().ok()).sum()
    }

    /// The kernel only turns to what it remembers of files when it finds
    /// little else to drop, gets it back with a delay, and kills when it finds
    /// nothing at all. So this only ever asks for more while some of a small
    /// reserve is left, and when that is gone waits for the rest to come in.
    fn make(&self) {
        const MB: u64 = 1 << 20;
        let goal = (self.max.saturating_sub(self.sum(&["anon"])) / 2) as usize / PAGE;
        let Some(memory) = Pages::new(RESERVE + goal) else { return };
        memory.offer(0, RESERVE);
        let mut taken = 0;
        let mut take = |pages: usize| {
            let pages = pages.min(goal - taken);
            memory.take(RESERVE + taken, pages);
            taken += pages;
            taken == goal
        };
        if take((self.left().saturating_sub(MB)) as usize / PAGE) {
            return;
        }
        loop {
            let reserve = memory.present(RESERVE);
            if reserve >= 8 {
                // One round of the kernel's takes back 64 pages.
                if take(if reserve > 128 { 16 } else { 1 }) {
                    return;
                }
                continue;
            }
            let came_in = (1..=30).any(|ms| {
                std::thread::sleep(Duration::from_millis(1));
                self.left() > 2 * MB || ms == 4 && self.cached() > 4 * MB
            });
            if !came_in {
                return;
            }
            memory.offer(0, RESERVE);
        }
    }
}

impl Drop for Headroom {
    /// None of it is of use once the walk is over.
    fn drop(&mut self) {
        if self.left() < self.max / 2 {
            self.make();
        }
    }
}

/// Memory of its own, straight from the kernel.
struct Pages {
    at: *mut c_void,
    len: usize,
}

impl Pages {
    fn new(pages: usize) -> Option<Pages> {
        let len = pages * PAGE;
        let (rw, private) = (libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS);
        let at = unsafe { libc::mmap(std::ptr::null_mut(), len, rw, private, -1, 0) };
        if at == libc::MAP_FAILED {
            return None;
        }
        // Huge pages would come 512 at a time.
        unsafe { libc::madvise(at, len, libc::MADV_NOHUGEPAGE) };
        Some(Pages { at, len })
    }

    fn take(&self, from: usize, pages: usize) {
        assert!((from + pages) * PAGE <= self.len);
        for page in from..from + pages {
            unsafe { self.at.cast::<u8>().add(page * PAGE).write_volatile(1) };
        }
    }

    /// Takes pages and lets the kernel have them back when it likes.
    fn offer(&self, from: usize, pages: usize) {
        self.take(from, pages);
        unsafe { libc::madvise(self.at.add(from * PAGE), pages * PAGE, libc::MADV_FREE) };
    }

    /// How many of the first pages the kernel has not taken back.
    fn present(&self, pages: usize) -> usize {
        let mut seen = vec![0u8; pages];
        assert!(pages * PAGE <= self.len);
        // Should it fail, none are, and asking stops.
        unsafe { libc::mincore(self.at, pages * PAGE, seen.as_mut_ptr().cast()) };
        seen.iter().filter(|p| **p & 1 != 0).count()
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.at, self.len) };
    }
}

pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr() as *mut _, buf.len() - 1) } != 0 {
        return String::new();
    }
    CStr::from_bytes_until_nul(&buf).unwrap_or_default().to_string_lossy().into_owned()
}

/// Whether kanshi has a console window to itself, which only happens when it
/// is double-clicked on Windows.
pub fn own_console() -> bool {
    false
}

pub fn open_browser(url: &str) {
    use std::process::{Command, Stdio};
    let child =
        Command::new("xdg-open").arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    if let Ok(mut child) = child {
        std::thread::spawn(move || child.wait());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_on_offer_is_counted_until_it_is_taken_back() {
        let memory = Pages::new(64).unwrap();
        assert_eq!(memory.present(64), 0);
        memory.offer(0, 32);
        memory.take(40, 8);
        // The kernel may take what is on offer whenever it likes.
        assert!((8..=40).contains(&memory.present(64)));
        assert!(memory.present(32) <= 32);
    }

    /// The numbers of a machine that has room to spare: nothing is asked for.
    #[test]
    fn room_is_only_made_when_it_runs_out() {
        let dir = crate::testing::TempDir::new();
        dir.file("memory.current", 0);
        std::fs::write(dir.path().join("memory.current"), "30000000\n").unwrap();
        std::fs::write(dir.path().join("memory.stat"), "anon 5\ninactive_file 4000\nactive_file 96\nfile 1\n").unwrap();
        let current = File::open(dir.path().join("memory.current")).unwrap();
        let stat = dir.path().join("memory.stat");
        let mut h = Headroom { max: 64_000_000, current, stat, calls: 0, every: LOOK_EVERY };
        assert_eq!((h.left(), h.cached()), (34_000_000, 4096));
        (0..LOOK_EVERY).for_each(|_| h.keep());
        assert_eq!((h.calls, h.every), (0, LOOK_EVERY));

        // Something else has it, which asking does not change.
        std::fs::write(dir.path().join("memory.current"), "63000000\n").unwrap();
        (0..LOOK_EVERY).for_each(|_| h.keep());
        assert_eq!(h.every, 2 * LOOK_EVERY);
    }
}
