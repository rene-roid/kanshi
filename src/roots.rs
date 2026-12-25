//! Decides which folders the storage map covers and reads how full their
//! volumes are.
//!
//! With no configuration it picks sensible roots for the platform: on Linux /
//! plus every drive mounted under /mnt, on Windows the system drive, the
//! user's profile folder and every other fixed drive. Explicit entries replace
//! that, and the word "auto" mixes the defaults back in.

use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::sys::lock;

/// One entry in the storage map. The label is the path as the user knows it;
/// the path is where kanshi reads it, which differs only inside a container,
/// where the host's / is mounted at KANSHI_HOST_ROOT.
#[derive(Clone, Debug, PartialEq)]
pub struct Root {
    pub label: String,
    pub path: String,
}

/// How long a resolved list is reused. Reading the mount table every tick
/// would be pointless for something that changes when a drive is plugged in.
const REUSE: Duration = Duration::from_secs(30);

pub struct Resolver {
    spec: Vec<String>,
    host_root: String,
    cached: Mutex<Option<(Instant, Arc<Vec<Root>>)>>,
}

impl Resolver {
    pub fn new(spec: Vec<String>, mut host_root: String) -> Resolver {
        if !host_root.is_empty() && !Path::new(&host_root).is_dir() {
            // The image sets KANSHI_HOST_ROOT=/hostfs; run without that mount,
            // the container's own filesystem is all there is to show.
            host_root.clear();
        }
        Resolver { spec, host_root, cached: Mutex::new(None) }
    }

    pub fn roots(&self) -> Arc<Vec<Root>> {
        let mut cached = lock(&self.cached);
        match &*cached {
            Some((at, list)) if at.elapsed() < REUSE => list.clone(),
            _ => {
                let list = Arc::new(self.resolve());
                *cached = Some((Instant::now(), list.clone()));
                list
            }
        }
    }

    /// The prefix host paths are read under, or "" on bare metal.
    pub fn host_root(&self) -> &str {
        &self.host_root
    }

    fn resolve(&self) -> Vec<Root> {
        let mut out: Vec<Root> = Vec::new();
        for entry in &self.spec {
            let found =
                if entry.eq_ignore_ascii_case("auto") { auto(&self.host_root) } else { vec![self.explicit(entry)] };
            for root in found {
                if !out.iter().any(|r| key(&r.path) == key(&root.path)) {
                    out.push(root);
                }
            }
        }
        out
    }

    /// Reads "label=path" or a bare path, which is labelled with itself as
    /// seen from the host. A folder there is comes first, since its name can
    /// have a = in it too.
    fn explicit(&self, entry: &str) -> Root {
        let (label, path) = match entry.split_once('=') {
            _ if self.find(entry).is_some() => ("", entry),
            Some((label, path)) if !path.is_empty() => (label, path),
            Some((path, _)) => ("", path),
            None => ("", entry),
        };
        let path = self.find(path).unwrap_or_else(|| path.to_string());
        let label = if label.is_empty() { self.host_path(&path).to_string() } else { label.to_string() };
        Root { label, path }
    }

    /// Where a folder can be read. Inside a container, a host path that does
    /// not exist there is looked up under the host root instead, so an old
    /// "/mnt/data" entry keeps working after its dedicated volume is gone.
    fn find(&self, path: &str) -> Option<String> {
        [path.to_string(), self.container_path(path)].into_iter().find(|p| Path::new(p).is_dir())
    }

    /// Strips the host root, turning "/hostfs/mnt/data" into "/mnt/data".
    pub fn host_path<'a>(&self, path: &'a str) -> &'a str {
        if self.host_root.is_empty() || !within(&self.host_root, path) {
            return path;
        }
        match path.get(self.host_root.len()..) {
            Some("") => "/",
            rest => rest.unwrap_or(path),
        }
    }

    /// The reverse: where a host path can be read.
    pub fn container_path(&self, path: &str) -> String {
        if self.host_root.is_empty() || within(&self.host_root, path) {
            return path.to_string();
        }
        format!("{}{path}", self.host_root)
    }

    /// Where a host path leads with the links in it followed. In a container
    /// the kernel cannot be asked: what a link points to is a place on the
    /// host, and it would look for it in the container.
    #[cfg(target_os = "linux")]
    pub fn followed(&self, path: &str) -> PathBuf {
        let top = Path::new(if self.host_root.is_empty() { "/" } else { &self.host_root });
        let names = |p: &Path| -> Vec<_> {
            let names = p.components().filter(|c| matches!(c, Component::Normal(_) | Component::ParentDir));
            names.map(|c| c.as_os_str().to_owned()).rev().collect()
        };
        let far = far_mounts(&std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default());
        let (mut out, mut left, mut links) = (top.to_path_buf(), names(Path::new(self.host_path(path))), 0);
        while let Some(name) = left.pop() {
            if name == ".." {
                if out != top {
                    out.pop();
                }
                continue;
            }
            out.push(name);
            if links < 40
                && !far.iter().any(|m| out.starts_with(m))
                && let Ok(to) = std::fs::read_link(&out)
            {
                links += 1;
                out.pop();
                if to.is_absolute() {
                    out = top.to_path_buf();
                }
                left.extend(names(&to));
            }
        }
        out
    }
}

/// Whether `path` is `dir` itself or somewhere below it, compared the way the
/// platform's filesystem does.
pub fn within(dir: &str, path: &str) -> bool {
    let (d, p) = (key(dir), key(path));
    match p.strip_prefix(&d) {
        Some(rest) => rest.is_empty() || d.ends_with(MAIN_SEPARATOR) || rest.starts_with(MAIN_SEPARATOR),
        None => false,
    }
}

/// A path without doubled or trailing separators, and with every ".." worked
/// out.
pub fn clean(path: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for c in Path::new(path).components() {
        match c {
            Component::ParentDir if out.file_name().is_some() => {
                out.pop();
            }
            Component::ParentDir if out.has_root() => {} // there is nothing above
            c => out.push(c),
        }
    }
    out
}

/// Normalises a path for comparison: clean, and on Windows lower case, since
/// NTFS treats C:\Users and c:\users as one folder.
pub fn key(path: &str) -> String {
    let p = clean(path).to_string_lossy().into_owned();
    if cfg!(windows) { p.to_lowercase().replace('/', "\\") } else { p }
}

/// How full the volume holding a root is.
pub struct Usage {
    pub total: u64,
    pub used: u64,
    pub free: u64,
    /// Tells volumes apart, so two roots on one share a single meter.
    pub volume: u64,
}

#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(windows)]
pub use windows::*;

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeMap;
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    use super::{Root, Usage};

    /// / plus every real filesystem mounted under /mnt.
    pub fn auto(host_root: &str) -> Vec<Root> {
        let base = if host_root.is_empty() { "/" } else { host_root };
        let mut out = vec![Root { label: "/".into(), path: base.into() }];
        let mounts = fs::read("/proc/self/mountinfo").unwrap_or_default();
        for path in mounts_under(&format!("{host_root}/mnt"), &String::from_utf8_lossy(&mounts)) {
            out.push(Root { label: path[host_root.len()..].to_string(), path });
        }
        out
    }

    /// Filesystems that can be mounted under /mnt but hold nothing worth
    /// mapping.
    const VIRTUAL: [&str; 28] = [
        "autofs",
        "binfmt_misc",
        "bpf",
        "cgroup",
        "cgroup2",
        "configfs",
        "debugfs",
        "devpts",
        "devtmpfs",
        "efivarfs",
        "fusectl",
        "hugetlbfs",
        "mqueue",
        "nsfs",
        "overlay",
        "proc",
        "pstore",
        "ramfs",
        "rpc_pipefs",
        "securityfs",
        "squashfs",
        "sysfs",
        "tmpfs",
        "tracefs",
        "nfsd",
        "fuse.gvfsd-fuse",
        "fuse.portal",
        "fuse.lxcfs",
    ];

    /// The mount points at or below `dir` in a mountinfo file, sorted. Inside a
    /// container the host's mounts appear under the host root because the bind
    /// mount of / is recursive, so the same code finds them in both places.
    pub fn mounts_under(dir: &str, mountinfo: &str) -> Vec<String> {
        // Keyed by mount point: a later line is mounted over an earlier one at
        // the same point, and the last is what a path lookup reaches.
        let mut points: BTreeMap<String, (String, &str)> = BTreeMap::new();
        for line in mountinfo.lines() {
            // 36 35 98:0 /mnt1 /mnt/parent rw,noatime master:1 - ext3 /dev/root rw
            let Some((pre, post)) = line.split_once(" - ") else { continue };
            let mut f = pre.split(' ').skip(2);
            let (Some(dev), Some(from), Some(point)) = (f.next(), f.next(), f.next()) else { continue };
            let point = unescape(point);
            if point == dir || point.strip_prefix(dir).is_some_and(|r| r.starts_with('/')) {
                points.insert(point, (format!("{dev} {from}"), post.split(' ').next().unwrap_or("")));
            }
        }
        // The same folder mounted at two points would be walked, and counted,
        // twice. Keep the first.
        let mut sources = Vec::new();
        points
            .into_iter()
            .filter(|(_, (source, kind))| {
                let new = !VIRTUAL.contains(kind) && *kind != "fuse.snapfuse" && !sources.contains(source);
                if new {
                    sources.push(source.clone());
                }
                new
            })
            .map(|(point, _)| point)
            .collect()
    }

    /// Where looking anything up may take for ever, with a server gone.
    pub fn far_mounts(mountinfo: &str) -> Vec<String> {
        let far = |kind: &str| {
            let known = ["9p", "afs", "autofs", "ceph", "cifs", "smb3"];
            kind.starts_with("nfs") || kind.starts_with("fuse") || known.contains(&kind)
        };
        let points = mountinfo.lines().filter_map(|line| {
            let (pre, post) = line.split_once(" - ")?;
            let point = pre.split(' ').nth(4)?;
            far(post.split(' ').next()?).then(|| unescape(point))
        });
        points.collect()
    }

    /// Reverses mountinfo's octal escapes ("\040" is a space).
    fn unescape(s: &str) -> String {
        let mut parts = s.split('\\');
        let mut out = parts.next().unwrap_or("").as_bytes().to_vec();
        for p in parts {
            match p.get(..3).and_then(|n| u8::from_str_radix(n, 8).ok()) {
                Some(c) => {
                    out.push(c);
                    out.extend_from_slice(&p.as_bytes()[3..]);
                }
                None => {
                    out.push(b'\\');
                    out.extend_from_slice(p.as_bytes());
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    pub fn usage(path: &str) -> Option<Usage> {
        let name = CString::new(path).ok()?;
        let mut st: libc::statvfs64 = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs64(name.as_ptr(), &mut st) } != 0 {
            return None;
        }
        // Counts are in fragments, as df reads them. Some FUSE and network
        // filesystems give a larger preferred I/O size as the block size.
        let unit = if st.f_frsize == 0 { st.f_bsize } else { st.f_frsize } as u64;
        Some(Usage {
            total: st.f_blocks * unit,
            // What is reserved for root is in neither figure, like df's.
            used: st.f_blocks.saturating_sub(st.f_bfree) * unit,
            free: st.f_bavail * unit,
            volume: fs::metadata(path).ok()?.dev(),
        })
    }
}

#[cfg(windows)]
mod windows {
    use std::env;
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumePathNameW,
    };
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;

    use super::{Root, Usage};
    use crate::sys::{narrow, wide};

    /// The system drive, the user's profile folder, then every other fixed
    /// drive. The profile folder sits on the system drive; the walk notices
    /// and covers both in one pass.
    pub fn auto(_: &str) -> Vec<Root> {
        let system = env::var("SystemDrive").unwrap_or_else(|_| "C:".into()).trim_end_matches('\\').to_string();
        let same = |p: String| Root { label: p.clone(), path: p };
        let mut out = vec![same(format!("{system}\\"))];
        let home = env::home_dir().filter(|h| h.is_dir()).and_then(|h| h.into_os_string().into_string().ok());
        out.extend(home.map(same));
        let mask = unsafe { GetLogicalDrives() };
        for i in (0..26u8).filter(|i| mask & (1 << i) != 0) {
            let drive = format!("{}:\\", (b'A' + i) as char);
            // Fixed covers internal disks and most external USB drives.
            // Network shares, optical drives and card readers are left out:
            // walking those is slow, and they come and go.
            let fixed = unsafe { GetDriveTypeW(wide(&drive).as_ptr()) } == DRIVE_FIXED;
            if !drive[..2].eq_ignore_ascii_case(&system) && fixed && Path::new(&drive).is_dir() {
                out.push(same(drive));
            }
        }
        out
    }

    pub fn usage(path: &str) -> Option<Usage> {
        let name = wide(path);
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        if unsafe { GetDiskFreeSpaceExW(name.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
            return None;
        }
        // The profile folder and C:\ are on the same volume; this says so.
        let mut buf = [0u16; 300];
        let known = unsafe { GetVolumePathNameW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } != 0;
        let volume = if known { narrow(&buf).to_string_lossy().to_lowercase() } else { path.to_lowercase() };
        let mut h = DefaultHasher::new();
        volume.hash(&mut h);
        Some(Usage { total, used: total - free, free: avail, volume: h.finish() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_contains_itself_and_what_is_below() {
        let sep = MAIN_SEPARATOR;
        let base = if cfg!(windows) { "C:\\" } else { "/" };
        let a = format!("{base}a");
        assert!(within(&a, &a) && within(&a, &format!("{a}{sep}b{sep}c")) && within(base, &a));
        assert!(!within(&format!("{a}{sep}b"), &a) && !within(&a, &format!("{a}x{sep}b")));
        assert_eq!(cfg!(windows), within(&a.to_uppercase(), &a));
    }

    #[test]
    fn paths_are_written_one_way() {
        let base = if cfg!(windows) { "c:/" } else { "/" };
        for (path, clean) in [
            ("a//b/", "a/b"),
            ("a/./b/.", "a/b"),
            ("x/../a/y/z/../../b", "a/b"),
            ("../../a", "a"),
            ("a/..", ""),
            ("a/..b", "a/..b"),
        ] {
            let clean = format!("{base}{clean}").replace('/', std::path::MAIN_SEPARATOR_STR);
            assert_eq!(key(&format!("{base}{path}")), clean);
        }
        let up = Path::new("..").join("..").join("a");
        assert_eq!(key("../../b/../a"), up.to_str().unwrap());
    }

    #[test]
    fn automatic_roots_exist_and_have_a_size() {
        let r = Resolver::new(vec!["auto".into()], String::new());
        for root in r.roots().iter() {
            assert!(Path::new(&root.path).is_dir(), "{root:?}");
            let u = usage(&root.path).unwrap();
            assert!(u.used <= u.total, "{root:?}");
        }
        assert!(!r.roots().is_empty());
        if cfg!(target_os = "linux") {
            assert_eq!(r.roots()[0], Root { label: "/".into(), path: "/".into() });
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_profile_folder_is_a_root_on_the_system_volume() {
        let r = Resolver::new(vec!["auto".into()], String::new()).roots();
        let home = std::env::home_dir().unwrap();
        let home = r.iter().find(|x| key(&x.path) == key(&home.to_string_lossy())).expect("no profile folder");
        assert_eq!(usage(&r[0].path).unwrap().volume, usage(&home.path).unwrap().volume);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mounts_leave_out_virtual_and_repeated_ones() {
        let info = r"21 1 252:0 / / rw,relatime shared:1 - ext4 /dev/mapper/vg-root rw
38 21 259:0 / /mnt/data rw,relatime shared:85 - ext4 /dev/nvme0n1 rw
39 21 0:40 / /mnt/tmp rw - tmpfs tmpfs rw
40 21 8:17 / /mnt/usb\040drive rw - vfat /dev/sdb1 rw
41 21 259:0 / /mnt/data-again rw - ext4 /dev/nvme0n1 rw
42 21 0:50 / /mnt/nas rw - nfs4 nas:/export rw
43 21 8:33 / /media/other rw - ext4 /dev/sdc1 rw
44 21 0:60 / /mnt rw - ext4 /dev/sdd1 rw
2639 2472 259:0 / /hostfs/mnt/data ro,relatime master:85 - ext4 /dev/nvme0n1 rw
";
        assert_eq!(mounts_under("/mnt", info), ["/mnt", "/mnt/data", "/mnt/nas", "/mnt/usb drive"]);
        assert_eq!(mounts_under("/hostfs/mnt", info), ["/hostfs/mnt/data"]);
        assert_eq!(far_mounts(info), ["/mnt/nas"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn links_lead_to_where_they_do_on_the_host() {
        use std::os::unix::fs::symlink;
        let dir = crate::testing::TempDir::new();
        let host = dir.path().to_str().unwrap().to_string();
        std::fs::create_dir_all(dir.path().join("srv/real/x")).unwrap();
        let link = |to: &str, name: &str| symlink(to, dir.path().join(name)).unwrap();
        link("/srv/real", "data");
        link("../../data/x", "srv/x");
        link("circle", "circle");
        let r = Resolver::new(vec![], host.clone());
        for (path, leads) in [
            ("/data", "srv/real"),
            ("/data/x/gone/..", "srv/real/x"),
            ("/srv/x", "srv/real/x"),
            ("/srv/real", "srv/real"),
            ("/circle/x", "circle/x"),
            ("/", ""),
        ] {
            assert_eq!(r.followed(path), dir.path().join(leads), "{path}");
        }
        assert_eq!(r.followed(&format!("{host}/data/x")), dir.path().join("srv/real/x"));

        // Without a host root that link means /srv/real.
        let r = Resolver::new(vec![], String::new());
        link("srv/real", "relative");
        assert_eq!(r.followed(&format!("{host}/relative/x")), dir.path().join("srv/real/x"));
        assert_eq!(r.followed(&format!("{host}/data/x")), Path::new("/srv/real/x"));
    }

    #[test]
    fn a_folder_can_have_an_equals_sign_in_its_name() {
        let dir = crate::testing::TempDir::new();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        std::fs::create_dir_all(path("a=b")).unwrap();
        let spec = vec![path("a=b"), format!("Films={}", path("a=b/gone"))];
        let r = Resolver::new(spec, String::new());
        let root = |label: String, path: String| Root { label, path };
        assert_eq!(*r.roots(), [root(path("a=b"), path("a=b")), root("Films".into(), path("a=b/gone"))]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_container_sees_host_paths() {
        let dir = crate::testing::TempDir::new();
        let host = dir.path().to_str().unwrap().to_string();
        std::fs::create_dir_all(dir.path().join("mnt/kanshi-test")).unwrap();
        std::fs::create_dir_all(dir.path().join("srv")).unwrap();
        let spec = vec![format!("/={host}"), "/mnt/kanshi-test".into(), format!("Media={host}/srv")];
        let r = Resolver::new(spec, host.clone());
        let root = |label: &str, path: String| Root { label: label.into(), path };
        assert_eq!(
            *r.roots(),
            [
                root("/", host.clone()),
                root("/mnt/kanshi-test", format!("{host}/mnt/kanshi-test")),
                root("Media", format!("{host}/srv")),
            ]
        );
        assert_eq!(r.container_path("/var/lib"), format!("{host}/var/lib"));
        assert_eq!(r.host_path(&format!("{host}/mnt/data")), "/mnt/data");
        assert_eq!(r.host_path(&host), "/");
    }
}
