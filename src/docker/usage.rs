//! What a container is using.
//!
//! The kernel accounts for every container by itself, and on the machine that
//! runs them those books can be read straight from the cgroup filesystem. That
//! is a few small reads per container, where the same question put to the
//! daemon costs it ten milliseconds of work each. The daemon is only asked
//! where that is not possible: on Windows, for a remote daemon, and on
//! machines still on the first version of cgroups.

use serde::Deserialize;
use std::collections::HashMap;

/// Totals as of one moment.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    /// Processor time since the container started.
    pub cpu_ns: Option<u64>,
    /// Without the page cache the kernel can drop, like `docker stats`.
    pub memory: u64,
    /// Bytes received and sent. None when it has no network of its own.
    pub net: Option<(u64, u64)>,
    /// What it could use at most, where the daemon was asked: it may be on
    /// another machine than this, or in a virtual one.
    pub limit: Option<u64>,
    pub cores: Option<u32>,
}

/* ── from the kernel ────────────────────────────────────────────────────── */

#[cfg(target_os = "linux")]
pub use kernel::Books;

#[cfg(target_os = "linux")]
mod kernel {
    use std::fs;
    use std::path::PathBuf;

    use super::Usage;
    use crate::vitals::linux::{fields, lines, number, traffic};

    /// Where the kernel keeps one container's accounts.
    pub struct Books {
        cgroup: PathBuf,
        netdev: Option<PathBuf>,
    }

    impl Books {
        /// Finds the cgroup of a running container. None sends the question to
        /// the daemon instead.
        pub fn find(host_root: &str, id: &str, pid: i64, own_network: bool) -> Option<Books> {
            let base = PathBuf::from(format!("{host_root}/sys/fs/cgroup"));
            // The two places Docker's cgroup drivers use, then wherever the
            // process says it is: a custom parent, or rootless Docker. From
            // inside a container that last answer is relative to somewhere
            // unknown ("/../…"), so it is of no use there.
            let told = fs::read_to_string(format!("{host_root}/proc/{pid}/cgroup")).unwrap_or_default();
            let told =
                told.lines().find_map(|l| l.strip_prefix("0::/")).filter(|p| p.contains(id) && !p.contains(".."));
            let cgroup = [format!("system.slice/docker-{id}.scope"), format!("docker/{id}")]
                .into_iter()
                .chain(told.map(String::from))
                .map(|p| base.join(p))
                .find(|p| p.join("cpu.stat").exists())?;
            // The cgroup carries the container's ID, so it is certain that the
            // process ID means the same process here and to the daemon.
            let netdev = own_network.then(|| PathBuf::from(format!("{host_root}/proc/{pid}/net/dev")));
            Some(Books { cgroup, netdev })
        }

        /// None once the container is gone.
        pub fn read(&self) -> Option<Usage> {
            let value = |raw: &[u8], key: &[u8]| {
                let line = lines(raw).find(|l| l.strip_prefix(key).is_some_and(|r| r.starts_with(b" ")))?;
                fields(line).nth(1).map(number)
            };
            let cpu = fs::read(self.cgroup.join("cpu.stat")).ok()?;
            let cpu_ns = value(&cpu, b"usage_usec").map(|us| us * 1000);
            // Missing when the memory controller is off, as on a Raspberry Pi
            // out of the box.
            let current: u64 = fs::read(self.cgroup.join("memory.current")).map_or(0, |b| number(&b));
            let stat = fs::read(self.cgroup.join("memory.stat")).unwrap_or_default();
            let memory = current.saturating_sub(value(&stat, b"inactive_file").unwrap_or(0));
            let net = self.netdev.as_ref().and_then(|p| container_traffic(&fs::read(p).ok()?));
            Some(Usage { cpu_ns, memory, net, ..Usage::default() })
        }
    }

    /// Sums the interfaces Docker gave a container. It names them eth0, eth1…;
    /// a tunnel the container opened itself, as a VPN one does, would count
    /// the same bytes again.
    pub fn container_traffic(netdev: &[u8]) -> Option<(u64, u64)> {
        let mut docker = None;
        let mut any = None;
        for line in lines(netdev) {
            let Some(colon) = line.iter().position(|b| *b == b':') else { continue };
            let name = line[..colon].trim_ascii();
            let (true, Some((rx, tx))) = (name != b"lo", traffic(&line[colon + 1..])) else { continue };
            let sum = if name.starts_with(b"eth") { &mut docker } else { &mut any };
            let (r, t) = sum.unwrap_or((0, 0));
            *sum = Some((r + rx, t + tx));
        }
        docker.or(any)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::testing::TempDir;

        const NETDEV: &[u8] = b"Inter-|   Receive                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:  999 1 0 0 0 0 0 0 999 1 0 0 0 0 0 0
  eth0:  100 1 0 0 0 0 0 0 200 1 0 0 0 0 0 0
  tun0:  90 1 0 0 0 0 0 0 190 1 0 0 0 0 0 0
  eth1:  1 1 0 0 0 0 0 0 2 1 0 0 0 0 0 0
";

        #[test]
        fn a_tunnel_inside_a_container_is_not_counted_twice() {
            assert_eq!(container_traffic(NETDEV), Some((101, 202)));
            assert_eq!(container_traffic(b"  lo: 1 1 0 0 0 0 0 0 1\nens3: 5 1 0 0 0 0 0 0 6\n"), Some((5, 6)));
            assert_eq!(container_traffic(b"  lo: 1 1 0 0 0 0 0 0 1\n"), None);
        }

        #[test]
        fn accounts_are_found_and_read() {
            let dir = TempDir::new();
            let root = dir.path().to_str().unwrap();
            let write = |p: &str, body: &[u8]| {
                let p = dir.path().join(p);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(p, body).unwrap();
            };
            assert!(Books::find(root, "abc", 7, true).is_none());

            write("proc/7/cgroup", b"0::/user.slice/docker-abc.scope\n");
            write("proc/7/net/dev", NETDEV);
            write("sys/fs/cgroup/user.slice/docker-abc.scope/cpu.stat", b"usage_usec 1500\nuser_usec 1000\n");
            write("sys/fs/cgroup/user.slice/docker-abc.scope/memory.current", b"5000\n");
            write("sys/fs/cgroup/user.slice/docker-abc.scope/memory.stat", b"anon 1\ninactive_file 2000\n");
            let b = Books::find(root, "abc", 7, true).unwrap();
            let want = Usage { cpu_ns: Some(1_500_000), memory: 3000, net: Some((101, 202)), ..Usage::default() };
            assert_eq!(b.read(), Some(want));
            let b = Books::find(root, "abc", 7, false).unwrap();
            assert_eq!(b.read().unwrap().net, None);

            write("proc/7/cgroup", b"0::/../docker-xyz.scope\n");
            assert!(Books::find(root, "xyz", 7, true).is_none(), "relative to an unknown place");
            fs::remove_dir_all(dir.path().join("sys")).unwrap();
            assert_eq!(b.read(), None);
        }
    }
}

/* ── from the daemon ────────────────────────────────────────────────────── */

/// The part of /containers/{id}/stats that is used.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Stats {
    cpu_stats: CpuStats,
    memory_stats: MemoryStats,
    networks: Option<HashMap<String, Traffic>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CpuStats {
    cpu_usage: CpuUsage,
    system_cpu_usage: Option<u64>,
    online_cpus: Option<u32>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CpuUsage {
    total_usage: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MemoryStats {
    usage: Option<u64>,
    limit: Option<u64>,
    stats: Option<MemoryDetail>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MemoryDetail {
    inactive_file: Option<u64>,
    cache: Option<u64>,
}

#[derive(Deserialize)]
struct Traffic {
    rx_bytes: u64,
    tx_bytes: u64,
}

impl Stats {
    pub fn usage(&self) -> Usage {
        // The second version of cgroups calls it inactive_file, the first
        // cache.
        let droppable = self.memory_stats.stats.as_ref().and_then(|s| s.inactive_file.or(s.cache)).unwrap_or(0);
        // Windows containers count in other units and leave the second one out.
        let known = self.cpu_stats.system_cpu_usage.is_some();
        let nets = self.networks.as_ref().filter(|n| !n.is_empty());
        Usage {
            cpu_ns: self.cpu_stats.cpu_usage.total_usage.filter(|_| known),
            memory: self.memory_stats.usage.unwrap_or(0).saturating_sub(droppable),
            net: nets.map(|n| n.values().fold((0, 0), |(r, t), n| (r + n.rx_bytes, t + n.tx_bytes))),
            limit: self.memory_stats.limit.filter(|l| *l > 0),
            cores: self.cpu_stats.online_cpus.filter(|c| *c > 0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_daemons_figures_leave_out_the_page_cache() {
        let usage = |s: &str| serde_json::from_str::<Stats>(s).unwrap().usage();
        let v2 = r#"{"cpu_stats":{"cpu_usage":{"total_usage":5},"system_cpu_usage":9,"online_cpus":6},
            "memory_stats":{"usage":100,"limit":1000,"stats":{"inactive_file":30,"cache":90}},
            "networks":{"eth0":{"rx_bytes":1,"tx_bytes":2},"eth1":{"rx_bytes":10,"tx_bytes":20}}}"#;
        let want = Usage { cpu_ns: Some(5), memory: 70, net: Some((11, 22)), limit: Some(1000), cores: Some(6) };
        assert_eq!(usage(v2), want);
        let v1 = r#"{"memory_stats":{"usage":100,"stats":{"cache":90}},"networks":{}}"#;
        assert_eq!(usage(v1), Usage { memory: 10, ..Usage::default() });
        assert_eq!(usage(r#"{"memory_stats":{},"networks":null}"#), Usage::default());
    }
}
