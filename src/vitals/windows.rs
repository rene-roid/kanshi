use std::fs::{File, OpenOptions};
use std::mem::{size_of, zeroed};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};
use std::time::Instant;

use windows_sys::Wdk::System::SystemInformation::{NtQuerySystemInformation, SystemProcessorPerformanceInformation};
use windows_sys::Win32::Foundation::STATUS_INFO_LENGTH_MISMATCH;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIfTable2, IF_TYPE_SOFTWARE_LOOPBACK, MIB_IF_TABLE2,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{DISK_PERFORMANCE, IOCTL_DISK_PERFORMANCE};
use windows_sys::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows_sys::Win32::System::SystemInformation::{GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX};

use super::{CpuTimes, DEVICES_EVERY, Memory, Pressure, Swap, memory_figures};

/// SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION as it is, with the two fields the
/// headers call reserved. Kernel time includes idle time.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessorTimes {
    idle: i64,
    kernel: i64,
    user: i64,
    dpc: i64,
    interrupt: i64,
    interrupts: u32,
}

pub struct Sys {
    times: Vec<ProcessorTimes>,
    disks: Vec<File>,
    disks_at: Option<Instant>,
}

impl Sys {
    pub fn new() -> Sys {
        Sys { times: vec![ProcessorTimes::default(); 64], disks: Vec::new(), disks_at: None }
    }

    pub fn cpu(&mut self) -> Vec<CpuTimes> {
        loop {
            let size = (self.times.len() * size_of::<ProcessorTimes>()) as u32;
            let mut n = 0u32;
            let status = unsafe {
                let buf = self.times.as_mut_ptr() as *mut _;
                NtQuerySystemInformation(SystemProcessorPerformanceInformation, buf, size, &mut n)
            };
            if status == STATUS_INFO_LENGTH_MISMATCH {
                self.times.resize(self.times.len() * 2, ProcessorTimes::default());
                continue;
            }
            if status != 0 {
                return Vec::new();
            }
            let count = n as usize / size_of::<ProcessorTimes>();
            return self.times[..count]
                .iter()
                .map(|t| {
                    let total = (t.kernel + t.user) as u64;
                    CpuTimes { busy: total.saturating_sub(t.idle as u64), total }
                })
                .collect();
        }
    }

    /// Windows has no swap partition in the Linux sense — its page file backs
    /// committed memory rather than overflowing RAM — so swap is reported as
    /// absent and the page leaves that meter out.
    pub fn memory(&mut self) -> (Memory, Swap) {
        unsafe {
            let mut m: MEMORYSTATUSEX = zeroed();
            m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut m) == 0 {
                return Default::default();
            }
            let mut p: PERFORMANCE_INFORMATION = zeroed();
            let known = GetPerformanceInfo(&mut p, size_of::<PERFORMANCE_INFORMATION>() as u32) != 0;
            let cached = if known { p.SystemCache as u64 * p.PageSize as u64 } else { 0 };
            (memory_figures(m.ullTotalPhys, m.ullAvailPhys, cached), Swap::default())
        }
    }

    /// Sums the physical adapters only. Hyper-V switches, WSL, VPN tunnels and
    /// the filter drivers stacked on an adapter all report the same bytes
    /// again.
    pub fn network(&mut self) -> Option<[u64; 2]> {
        const HARDWARE: u8 = 1 << 0;
        const FILTER: u8 = 1 << 1;
        unsafe {
            let mut table: *mut MIB_IF_TABLE2 = null_mut();
            if GetIfTable2(&mut table) != 0 || table.is_null() {
                return None;
            }
            let rows =
                std::slice::from_raw_parts((&raw const (*table).Table) as *const _, (*table).NumEntries as usize);
            let mut sum = [0, 0];
            for row in rows {
                let row: &windows_sys::Win32::NetworkManagement::IpHelper::MIB_IF_ROW2 = row;
                let flags = row.InterfaceAndOperStatusFlags._bitfield;
                if flags & HARDWARE != 0 && flags & FILTER == 0 && row.Type != IF_TYPE_SOFTWARE_LOOPBACK {
                    sum[0] += row.InOctets;
                    sum[1] += row.OutOctets;
                }
            }
            FreeMibTable(table as *const _);
            Some(sum)
        }
    }

    /// Sums every physical drive. Opening one with no access rights is enough
    /// for this call, so it needs no administrator.
    pub fn disk(&mut self) -> Option<[u64; 2]> {
        if self.disks_at.is_none_or(|t| t.elapsed() > DEVICES_EVERY) {
            self.disks_at = Some(Instant::now());
            // Numbers can have gaps after a disk is removed, so every slot is
            // tried rather than stopping at the first miss.
            self.disks = (0..32)
                .filter_map(|i| OpenOptions::new().access_mode(0).open(format!(r"\\.\PhysicalDrive{i}")).ok())
                .collect();
        }
        let mut sum = None;
        for d in &self.disks {
            unsafe {
                let mut perf: DISK_PERFORMANCE = zeroed();
                let mut n = 0u32;
                let (out, size) = (&raw mut perf as *mut _, size_of::<DISK_PERFORMANCE>() as u32);
                if DeviceIoControl(d.as_raw_handle(), IOCTL_DISK_PERFORMANCE, null(), 0, out, size, &mut n, null_mut())
                    != 0
                {
                    let s = sum.get_or_insert([0, 0]);
                    s[0] += perf.BytesRead as u64;
                    s[1] += perf.BytesWritten as u64;
                }
            }
        }
        sum
    }

    pub fn uptime(&self) -> u64 {
        unsafe { GetTickCount64() / 1000 }
    }

    // Windows keeps no load average and no pressure figures, and its only CPU
    // temperature (an ACPI zone, over WMI) needs an administrator and is wrong
    // on most desktop boards. The page hides all three.
    pub fn load(&mut self) -> Option<[f64; 3]> {
        None
    }
    pub fn temperature(&mut self) -> Option<f64> {
        None
    }
    pub fn pressure(&mut self, _: Instant) -> Option<Pressure> {
        None
    }
}
