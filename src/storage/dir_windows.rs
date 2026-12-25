//! Reads directories with GetFileInformationByHandleEx, which hands back the
//! names, attributes and sizes on disk of a whole batch of entries at once, so
//! no file has to be opened to size it.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem as fs;

use super::Stop;
use super::walk::{Meta, Seen};

pub const SEPARATOR: char = '\\';

/// NTFS takes C:\Users and c:\users for the same folder.
pub fn name_key(name: &str) -> String {
    name.to_lowercase()
}

/// A folder. It is only held open while it is read, since Windows will not
/// rename a folder that has something open inside it.
pub struct Dir {
    /// Without the NUL.
    path: Vec<u16>,
    /// Inside the Windows folder, whose component store hard-links most of
    /// System32. Anywhere else hard links are so rare that telling them apart
    /// would cost more than it saves.
    system: bool,
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

fn system_folder() -> &'static [u16] {
    static PATH: OnceLock<Vec<u16>> = OnceLock::new();
    PATH.get_or_init(|| std::env::var_os("SystemRoot").map(|p| long(Path::new(&p))).unwrap_or_default())
}

/// The path in the \\?\ form, which lifts the limit of 260 characters.
fn long(path: &Path) -> Vec<u16> {
    let p: Vec<u16> = path.as_os_str().encode_wide().map(|c| if c == b'/' as u16 { b'\\' as u16 } else { c }).collect();
    let prefix = |s: &str| p.starts_with(&s.encode_utf16().collect::<Vec<_>>());
    let (new, skip) = match () {
        _ if prefix(r"\\?\") => ("", 0),
        _ if prefix(r"\\") => (r"\\?\UNC\", 2),
        _ => (r"\\?\", 0),
    };
    new.encode_utf16().chain(p[skip..].iter().copied()).collect()
}

fn same_name(a: &[u16], b: &[u16]) -> bool {
    a.len() == b.len() && String::from_utf16_lossy(a).to_lowercase() == String::from_utf16_lossy(b).to_lowercase()
}

impl Dir {
    pub fn open(path: &Path) -> io::Result<Dir> {
        let dir = Dir { path: long(path), system: crate::roots::within(&env_system(), &path.to_string_lossy()) };
        dir.handle().map(|_| dir)
    }

    pub fn meta(&self) -> io::Result<Meta> {
        // A walk never comes to another volume here anyway: folders one is
        // mounted in are links, and those are passed over.
        Ok(Meta { dir: true, file: false, dev: 0, ino: 0, links: 1, size: 0, len: 0, ctime: 0, mtime: 0 })
    }

    pub fn enter(&self, rd: &mut Reader, name: &str) -> Option<(String, Dir)> {
        let want: Vec<u16> = name.encode_utf16().collect();
        let mut found = None;
        let _ = rd.each(self, |raw, meta| {
            if meta.dir && found.is_none() && same_name(raw, &want) {
                found = Some(raw.to_vec());
            }
            Ok(())
        });
        let found = found?;
        Some((String::from_utf16_lossy(&found), self.join(&found)))
    }

    fn join(&self, name: &[u16]) -> Dir {
        let mut path = self.path.clone();
        if path.last() != Some(&(b'\\' as u16)) {
            path.push(b'\\' as u16);
        }
        path.extend_from_slice(name);
        let system = self.system || path.len() == system_folder().len() && same_name(&path, system_folder());
        Dir { path, system }
    }

    fn handle(&self) -> io::Result<Handle> {
        let path: Vec<u16> = self.path.iter().copied().chain([0]).collect();
        let share = fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE | fs::FILE_SHARE_DELETE;
        let h = unsafe {
            let flags = fs::FILE_FLAG_BACKUP_SEMANTICS;
            fs::CreateFileW(path.as_ptr(), fs::FILE_LIST_DIRECTORY, share, null(), fs::OPEN_EXISTING, flags, null_mut())
        };
        if h == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { Ok(Handle(h)) }
    }
}

fn env_system() -> String {
    // Something no path is inside of, if it is not set.
    std::env::var("SystemRoot").unwrap_or_else(|_| "?".into())
}

pub struct Reader {
    /// Of u64s, for the alignment the records need.
    buf: Box<[u64]>,
    name: String,
}

impl Reader {
    pub fn new() -> Reader {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(privilege::enable_backup);
        Reader { buf: vec![0u64; 8 * 1024].into(), name: String::new() }
    }

    pub fn open(&mut self, parent: &Dir, name: &[u8]) -> io::Result<Dir> {
        let name: Vec<u16> = String::from_utf8_lossy(name).encode_utf16().collect();
        Ok(parent.join(&name))
    }

    pub fn open_path(&mut self, parent: &Dir, name: &[u8]) -> io::Result<Dir> {
        self.open(parent, name)
    }

    /// Only an index asks for this, and there is none on Windows.
    pub fn stat(&mut self, _: &Dir, _: &[u8]) -> io::Result<Meta> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn read(
        &mut self,
        dir: &Dir,
        mut visit: impl FnMut(Seen) -> Result<bool, Stop>,
    ) -> io::Result<Result<bool, Stop>> {
        let mut text = std::mem::take(&mut self.name);
        let r = self.each(dir, |name, meta| {
            text.clear();
            text.extend(char::decode_utf16(name.iter().copied()).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)));
            visit(Seen::Entry(text.as_bytes(), meta)).map(drop)
        });
        self.name = text;
        r
    }

    fn each(
        &mut self,
        dir: &Dir,
        mut visit: impl FnMut(&[u16], &Meta) -> Result<(), Stop>,
    ) -> io::Result<Result<bool, Stop>> {
        let handle = dir.handle()?;
        let mut first = true;
        loop {
            let size = (self.buf.len() * 8) as u32;
            let ok = unsafe {
                let buf = self.buf.as_mut_ptr().cast();
                fs::GetFileInformationByHandleEx(handle.0, fs::FileIdBothDirectoryInfo, buf, size)
            };
            if ok == 0 {
                let e = io::Error::last_os_error();
                let end = e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32);
                // Opened, but listing it was refused; or a read error part-way.
                return if first && !end { Err(e) } else { Ok(Ok(end)) };
            }
            first = false;
            let mut at = 0usize;
            loop {
                let (info, name) = unsafe {
                    let p = self.buf.as_ptr().cast::<u8>().add(at).cast::<fs::FILE_ID_BOTH_DIR_INFO>();
                    let name = (&raw const (*p).FileName).cast::<u16>();
                    (&*p, std::slice::from_raw_parts(name, (*p).FileNameLength as usize / 2))
                };
                if let Some(meta) = meta(info, name, dir.system)
                    && let Err(stop) = visit(name, &meta)
                {
                    return Ok(Err(stop));
                }
                if info.NextEntryOffset == 0 {
                    break;
                }
                at += info.NextEntryOffset as usize;
            }
        }
    }
}

fn meta(e: &fs::FILE_ID_BOTH_DIR_INFO, name: &[u16], system: bool) -> Option<Meta> {
    const DOT: u16 = b'.' as u16;
    // Junctions, symlinks and mounted folders all say they stand for another
    // name. Following them would loop, or count a folder twice. OneDrive's
    // placeholders do not, so they are walked. The tag is where the size of
    // the extended attributes would be.
    const NAME_SURROGATE: u32 = 0x2000_0000;
    if e.FileAttributes & fs::FILE_ATTRIBUTE_REPARSE_POINT != 0 && e.EaSize & NAME_SURROGATE != 0
        || matches!(name, [DOT] | [DOT, DOT])
    {
        return None;
    }
    let dir = e.FileAttributes & fs::FILE_ATTRIBUTE_DIRECTORY != 0;
    Some(Meta {
        dir,
        file: !dir,
        dev: 0,
        ino: e.FileId as u64,
        // How many names there are takes opening the file. More than will ever
        // turn up keeps it from being forgotten too soon.
        links: if system && !dir { u32::MAX } else { 1 },
        size: if dir { 0 } else { e.AllocationSize as u64 },
        len: if dir { 0 } else { e.EndOfFile as u64 },
        ctime: e.ChangeTime,
        mtime: 0,
    })
}

/// There is no index on Windows: a folder's times there do not tell all an
/// index has to know.
pub fn keeps_ctime(_: &Dir) -> bool {
    false
}

/// Windows has no figure for this that is as cheap to read as Linux's.
pub fn disk_busy() -> bool {
    false
}

mod privilege {
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
        TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// Folders that shut out even administrators are still counted when kanshi
    /// runs as one. This only grants reading, and nothing is ever opened to
    /// write.
    pub fn enable_backup() {
        unsafe {
            let mut token: HANDLE = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token) == 0 {
                return;
            }
            let mut p: TOKEN_PRIVILEGES = std::mem::zeroed();
            let name = crate::sys::wide("SeBackupPrivilege");
            if LookupPrivilegeValueW(null(), name.as_ptr(), &mut p.Privileges[0].Luid) != 0 {
                p.PrivilegeCount = 1;
                p.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
                AdjustTokenPrivileges(token, 0, &p, 0, null_mut(), null_mut());
            }
            CloseHandle(token);
        }
    }
}
