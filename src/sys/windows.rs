use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io;
use std::mem::{size_of, zeroed};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawSocket, FromRawSocket, OwnedSocket, RawSocket};
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::time::Duration;

use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, FILETIME};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock as ws;
use windows_sys::Win32::System::Console::{GetConsoleProcessList, SetConsoleCtrlHandler};
use windows_sys::Win32::System::Threading as th;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::access::Interface;

pub type Sock = RawSocket;

pub fn sock(s: &impl AsRawSocket) -> Sock {
    s.as_raw_socket()
}

/// A NUL-terminated UTF-16 string for a Windows call.
pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

/// The reverse, up to the first NUL.
pub fn narrow(s: &[u16]) -> OsString {
    OsString::from_wide(&s[..s.iter().position(|c| *c == 0).unwrap_or(s.len())])
}

fn check(r: i32) -> io::Result<()> {
    if r == ws::SOCKET_ERROR { Err(io::Error::from_raw_os_error(unsafe { ws::WSAGetLastError() })) } else { Ok(()) }
}

fn set(s: RawSocket, level: i32, name: i32, value: i32) -> io::Result<()> {
    check(unsafe { ws::setsockopt(s as _, level, name, &value as *const i32 as *const u8, 4) })
}

pub fn listen(addr: SocketAddr) -> io::Result<TcpListener> {
    let family = if addr.is_ipv4() { ws::AF_INET } else { ws::AF_INET6 };
    let raw = unsafe {
        ws::WSASocketW(
            family as i32,
            ws::SOCK_STREAM,
            ws::IPPROTO_TCP,
            null(),
            0,
            ws::WSA_FLAG_OVERLAPPED | ws::WSA_FLAG_NO_HANDLE_INHERIT,
        )
    };
    if raw == ws::INVALID_SOCKET {
        return Err(io::Error::from_raw_os_error(unsafe { ws::WSAGetLastError() }));
    }
    let owned = unsafe { OwnedSocket::from_raw_socket(raw as RawSocket) };
    let s = raw as RawSocket;
    // Without it another program could bind the same port over kanshi's.
    set(s, ws::SOL_SOCKET, ws::SO_EXCLUSIVEADDRUSE, 1)?;
    let _ = set(s, ws::IPPROTO_TCP, ws::TCP_NODELAY, 1);
    match addr {
        SocketAddr::V4(a) => {
            let mut sa: ws::SOCKADDR_IN = unsafe { zeroed() };
            sa.sin_family = ws::AF_INET;
            sa.sin_port = a.port().to_be();
            sa.sin_addr.S_un.S_addr = u32::from_ne_bytes(a.ip().octets());
            bind(raw, &sa)?;
        }
        SocketAddr::V6(a) => {
            set(s, ws::IPPROTO_IPV6, ws::IPV6_V6ONLY, 1)?;
            let mut sa: ws::SOCKADDR_IN6 = unsafe { zeroed() };
            sa.sin6_family = ws::AF_INET6;
            sa.sin6_port = a.port().to_be();
            sa.sin6_addr.u.Byte = a.ip().octets();
            bind(raw, &sa)?;
        }
    }
    check(unsafe { ws::listen(raw, 128) })?;
    Ok(TcpListener::from(owned))
}

fn bind<T>(s: ws::SOCKET, addr: &T) -> io::Result<()> {
    check(unsafe { ws::bind(s, addr as *const T as *const ws::SOCKADDR, size_of::<T>() as i32) })
}

pub fn poll(socks: &[Sock], timeout: Option<Duration>) -> io::Result<Vec<bool>> {
    let mut fds: Vec<ws::WSAPOLLFD> =
        socks.iter().map(|s| ws::WSAPOLLFD { fd: *s as _, events: ws::POLLRDNORM, revents: 0 }).collect();
    let ms = timeout.map_or(-1, |t| t.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32);
    check(unsafe { ws::WSAPoll(fds.as_mut_ptr(), fds.len() as u32, ms) })?;
    Ok(fds.iter().map(|f| f.revents != 0).collect())
}

/// Windows can only report address changes through a callback, so addresses
/// are looked at on a timer instead; see listen.rs.
pub enum AddressWatch {}

impl AddressWatch {
    pub fn new() -> Option<AddressWatch> {
        None
    }
    pub fn sock(&self) -> Sock {
        match *self {}
    }
    pub fn drain(&self) {
        match *self {}
    }
}

/// The interfaces that are up and are not loopback.
pub fn interfaces() -> Vec<Interface> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut len = 16 * 1024u32;
    // Of u64s, for the alignment the structures need.
    let mut buf: Vec<u64>;
    loop {
        buf = vec![0; len as usize / 8 + 1];
        let first = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
        match unsafe { GetAdaptersAddresses(ws::AF_UNSPEC as u32, flags, null(), first, &mut len) } {
            0 => break,
            ERROR_BUFFER_OVERFLOW => continue,
            _ => return Vec::new(),
        }
    }
    let mut out = Vec::new();
    unsafe {
        let mut next = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while let Some(a) = next.as_ref() {
            next = a.Next;
            if a.OperStatus != IfOperStatusUp || a.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
                continue;
            }
            let mut addrs = Vec::new();
            let mut unicast = a.FirstUnicastAddress;
            while let Some(u) = unicast.as_ref() {
                unicast = u.Next;
                let Some(sa) = u.Address.lpSockaddr.as_ref() else { continue };
                if sa.sa_family == ws::AF_INET {
                    let v4 = &*(u.Address.lpSockaddr as *const ws::SOCKADDR_IN);
                    addrs.push(IpAddr::V4(Ipv4Addr::from(v4.sin_addr.S_un.S_addr.to_ne_bytes())));
                } else if sa.sa_family == ws::AF_INET6 {
                    let v6 = &*(u.Address.lpSockaddr as *const ws::SOCKADDR_IN6);
                    addrs.push(IpAddr::V6(Ipv6Addr::from(v6.sin6_addr.u.Byte)));
                }
            }
            let mut n = 0;
            while *a.FriendlyName.add(n) != 0 {
                n += 1;
            }
            let name = String::from_utf16_lossy(std::slice::from_raw_parts(a.FriendlyName, n));
            out.push(Interface { name, addrs });
        }
    }
    out
}

static ON_STOP: OnceLock<fn()> = OnceLock::new();

/// Calls `f` when the console is closed or Ctrl+C is pressed.
pub fn on_stop(f: fn()) {
    unsafe extern "system" fn handler(_: u32) -> i32 {
        if let Some(f) = ON_STOP.get() {
            f();
        }
        // Windows ends the process once this returns, so give the shutdown
        // the few seconds it may take; it exits by itself before that.
        std::thread::sleep(Duration::from_secs(8));
        1
    }
    if ON_STOP.set(f).is_ok() {
        unsafe { SetConsoleCtrlHandler(Some(handler), 1) };
    }
}

pub fn tune() {}

/// Background mode lowers the calling thread's CPU, disk and memory priority.
pub fn yield_to_others(_idle: bool) {
    unsafe { th::SetThreadPriority(th::GetCurrentThread(), th::THREAD_MODE_BACKGROUND_BEGIN) };
}

/// CPU time the calling thread has used.
pub fn thread_cpu() -> Duration {
    let mut t: [FILETIME; 4] = unsafe { zeroed() };
    let [created, exited, kernel, user] = &mut t;
    unsafe { th::GetThreadTimes(th::GetCurrentThread(), created, exited, kernel, user) };
    let ticks = |t: &FILETIME| (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64;
    Duration::from_nanos((ticks(&t[2]) + ticks(&t[3])) * 100)
}

pub fn drop_cache(_: &File) {}

/// Nothing here counts what the system caches against a program.
pub struct Headroom;

impl Headroom {
    pub fn new() -> Option<Headroom> {
        None
    }

    pub fn keep(&mut self) {}
}

pub fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

/// Whether kanshi.exe has a console window to itself, which is what happens
/// when it is double-clicked in Explorer rather than started from a terminal
/// (where the shell shares the console).
pub fn own_console() -> bool {
    let mut ids = [0u32; 2];
    unsafe { GetConsoleProcessList(ids.as_mut_ptr(), 2) == 1 }
}

pub fn open_browser(url: &str) {
    let (verb, url) = (wide("open"), wide(url));
    unsafe { ShellExecuteW(null_mut::<c_void>(), verb.as_ptr(), url.as_ptr(), null(), null(), SW_SHOWNORMAL) };
}
