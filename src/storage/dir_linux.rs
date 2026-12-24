//! Reads directories with getdents64 and fstatat.
//!
//! Everything is relative to an open directory, so the kernel resolves one
//! name at a time rather than a whole path, and nothing is allocated per
//! entry. The entries of each batch are looked at in the order of their inode
//! numbers: that is the order they lie in on the disk, whereas ext4 lists them
//! by a hash of their names, which reads the same blocks over and over.

use std::ffi::CString;
use std::io;
use std::mem::zeroed;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::{Meta, Seen, Stop};

pub const SEPARATOR: char = '/';

/// How one name appears in a cache key.
pub fn name_key(name: &str) -> String {
    name.to_string()
}

pub struct Dir(OwnedFd);

const FLAGS: i32 = libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW;

fn meta(r: i32, st: &libc::stat) -> io::Result<Meta> {
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    let nanos = |s: i64, ns: i64| s.saturating_mul(1_000_000_000).saturating_add(ns);
    Ok(Meta {
        dir: st.st_mode & libc::S_IFMT == libc::S_IFDIR,
        file: st.st_mode & libc::S_IFMT == libc::S_IFREG,
        dev: st.st_dev,
        ino: st.st_ino,
        links: u32::try_from(st.st_nlink).unwrap_or(u32::MAX),
        size: st.st_blocks as u64 * 512,
        len: st.st_size as u64,
        ctime: nanos(st.st_ctime, st.st_ctime_nsec),
        mtime: nanos(st.st_mtime, st.st_mtime_nsec),
    })
}

impl Dir {
    /// Opens a folder by its path, which must not be a link itself.
    pub fn open(path: &Path) -> io::Result<Dir> {
        let name = CString::new(path.as_os_str().as_bytes())?;
        Self::at(libc::AT_FDCWD, name.as_bytes_with_nul(), libc::O_RDONLY)
    }

    /// `name` ends in a NUL.
    fn at(parent: RawFd, name: &[u8], mode: i32) -> io::Result<Dir> {
        let fd = unsafe { libc::openat(parent, name.as_ptr().cast(), FLAGS | mode) };
        if fd < 0 { Err(io::Error::last_os_error()) } else { Ok(Dir(unsafe { OwnedFd::from_raw_fd(fd) })) }
    }

    pub fn meta(&self) -> io::Result<Meta> {
        let mut st: libc::stat = unsafe { zeroed() };
        let r = unsafe { libc::fstat(self.0.as_raw_fd(), &mut st) };
        meta(r, &st)
    }

    /// Finds the folder called `name` in this one and opens it. The name comes
    /// back as the disk spells it.
    pub fn enter(&self, _: &mut Reader, name: &str) -> Option<(String, Dir)> {
        let c = CString::new(name).ok()?;
        Some((name.to_string(), Self::at(self.0.as_raw_fd(), c.as_bytes_with_nul(), libc::O_RDONLY).ok()?))
    }
}

struct Entry {
    ino: u64,
    name: u32,
    file: bool,
}

/// The buffers reading takes, kept from one folder to the next.
pub struct Reader {
    /// Of u64s, for the alignment the records need.
    buf: Box<[u64]>,
    batch: Vec<Entry>,
    name: Vec<u8>,
}

// struct linux_dirent64: d_ino (8), d_off (8), d_reclen (2), d_type (1), d_name.
const RECLEN: usize = 16;
const TYPE: usize = 18;
const NAME: usize = 19;

impl Reader {
    pub fn new() -> Reader {
        Reader { buf: vec![0u64; 8 * 1024].into(), batch: Vec::new(), name: Vec::new() }
    }

    fn name(&mut self, name: &[u8]) -> *const libc::c_char {
        self.name.clear();
        self.name.extend_from_slice(name);
        self.name.push(0);
        self.name.as_ptr().cast()
    }

    /// Opens a folder in `parent` to read it.
    pub fn open(&mut self, parent: &Dir, name: &[u8]) -> io::Result<Dir> {
        self.name(name);
        Dir::at(parent.0.as_raw_fd(), &self.name, libc::O_RDONLY)
    }

    /// Opens a folder only to look at things in it by name, which is cheaper.
    pub fn open_path(&mut self, parent: &Dir, name: &[u8]) -> io::Result<Dir> {
        self.name(name);
        Dir::at(parent.0.as_raw_fd(), &self.name, libc::O_PATH)
    }

    pub fn stat(&mut self, dir: &Dir, name: &[u8]) -> io::Result<Meta> {
        let name = self.name(name);
        stat(dir, name)
    }

    /// Shows every folder and regular file in `dir` to `visit`, files first by
    /// their inode alone. The outer error is a folder that could not be read
    /// at all, the inner one `visit` calling an end to it. False when only a
    /// part of it could be read, or its names and not what they stand for.
    pub fn read(
        &mut self,
        dir: &Dir,
        mut visit: impl FnMut(Seen) -> Result<bool, Stop>,
    ) -> io::Result<Result<bool, Stop>> {
        let fd = dir.0.as_raw_fd();
        let (mut first, mut whole) = (true, true);
        loop {
            let size = self.buf.len() * 8;
            let n = unsafe { libc::syscall(libc::SYS_getdents64, fd, self.buf.as_mut_ptr(), size) };
            if n < 0 && first {
                return Err(io::Error::last_os_error());
            }
            if n <= 0 {
                return Ok(Ok(n == 0 && whole));
            }
            first = false;
            let bytes = unsafe { std::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>(), n as usize) };
            self.batch.clear();
            let mut at = 0;
            while at < bytes.len() {
                let ino = u64::from_ne_bytes(bytes[at..at + 8].try_into().unwrap());
                let len = u16::from_ne_bytes([bytes[at + RECLEN], bytes[at + RECLEN + 1]]) as usize;
                let name = &bytes[at + NAME..at + len];
                // The type comes with the name, so links, sockets and devices
                // are passed over without looking at them at all.
                let wanted = matches!(bytes[at + TYPE], libc::DT_DIR | libc::DT_REG | libc::DT_UNKNOWN);
                if wanted && !name.starts_with(b".\0") && !name.starts_with(b"..\0") {
                    self.batch.push(Entry { ino, name: (at + NAME) as u32, file: bytes[at + TYPE] == libc::DT_REG });
                }
                at += len;
            }
            self.batch.sort_unstable_by_key(|e| e.ino);
            for e in &self.batch {
                if e.file {
                    match visit(Seen::Listed(e.ino)) {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(stop) => return Ok(Err(stop)),
                    }
                }
                let raw = &bytes[e.name as usize..];
                let Ok(m) = stat(dir, raw.as_ptr().cast()) else {
                    // Gone since, or a mount that is not for everyone. But in
                    // a folder without the x permission it is all of them.
                    whole &= stat(dir, c".".as_ptr()).is_ok();
                    continue;
                };
                if !m.dir && !m.file {
                    continue;
                }
                let name = &raw[..raw.iter().position(|b| *b == 0).unwrap_or(raw.len())];
                if let Err(stop) = visit(Seen::Entry(name, &m)) {
                    return Ok(Err(stop));
                }
            }
        }
    }
}

fn stat(dir: &Dir, name: *const libc::c_char) -> io::Result<Meta> {
    let mut st: libc::stat = unsafe { zeroed() };
    let flags = libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT;
    let r = unsafe { libc::fstatat(dir.0.as_raw_fd(), name, &mut st, flags) };
    meta(r, &st)
}

/// Whether a folder's ctime can be relied on to move with every change to what
/// is in it. FAT and exFAT may not keep one, a network or FUSE mount answers
/// for a server nobody here can vouch for, and overlayfs can give a folder a
/// new inode.
pub fn keeps_ctime(dir: &Dir) -> bool {
    let mut fs: libc::statfs64 = unsafe { zeroed() };
    if unsafe { libc::fstatfs64(dir.0.as_raw_fd(), &mut fs) } != 0 {
        return false;
    }
    matches!(
        fs.f_type as u32,
        0xEF53 // ext2, ext3, ext4
        | 0x5846_5342 // xfs
        | 0x9123_683E // btrfs
        | 0x0102_1994 // tmpfs
        | 0xF2F5_2010 // f2fs
    )
}

/// Whether everything on the machine has been stalled on the disk more than a
/// tenth of the last ten seconds. That is no time for a walk nobody waits for.
pub fn disk_busy() -> bool {
    let raw = std::fs::read_to_string("/proc/pressure/io").unwrap_or_default();
    let avg = raw.lines().find_map(|l| l.strip_prefix("full avg10=")?.split(' ').next()?.parse::<f64>().ok());
    avg.is_some_and(|v| v > 10.0)
}
