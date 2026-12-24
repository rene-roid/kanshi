//! Decides which addresses the dashboard listens on.
//!
//! Kanshi has no login, so who can reach it is decided entirely by where it
//! listens. Loopback is always on: whatever else is chosen, the machine itself
//! can open http://localhost:<port>. On top of that the mode can add the
//! machine's Tailscale addresses, its private LAN addresses, explicit
//! addresses, or every interface at once.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use serde::Serialize;

pub const LOOP4: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
pub const LOOP6: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);
pub const ANY4: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
pub const ANY6: IpAddr = IpAddr::V6(Ipv6Addr::UNSPECIFIED);

/// A parsed access setting. The default is "local".
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mode {
    pub lan: bool,
    pub tailscale: bool,
    pub all: bool,
    pub ips: Vec<IpAddr>,
}

impl Mode {
    /// Reads a comma-separated list such as "lan,tailscale". Explicit
    /// addresses may be mixed in.
    pub fn parse(spec: &str) -> Result<Mode, String> {
        let mut m = Mode::default();
        for tok in spec.split(',') {
            let tok = tok.trim().to_lowercase();
            match tok.as_str() {
                "" | "local" | "localhost" | "loopback" => {}
                "lan" | "wlan" | "wifi" | "network" => m.lan = true,
                "tailscale" | "ts" | "tailnet" => m.tailscale = true,
                "all" | "any" | "everywhere" | "*" => m.all = true,
                _ => match tok.trim_matches(['[', ']']).parse::<IpAddr>() {
                    Err(_) => {
                        return Err(format!(
                            "unknown access mode {tok:?} (want local, lan, tailscale, all or an IP address)"
                        ));
                    }
                    Ok(ip) => {
                        let ip = ip.to_canonical();
                        if ip.is_unspecified() {
                            m.all = true;
                        } else if !ip.is_loopback() && !m.ips.contains(&ip) {
                            m.ips.push(ip);
                        }
                    }
                },
            }
        }
        Ok(m)
    }

    /// Whether the addresses depend on the machine's interfaces, and so have
    /// to be looked at again as they come and go.
    pub fn dynamic(&self) -> bool {
        !self.all && (self.lan || self.tailscale || !self.ips.is_empty())
    }

    /// The addresses to listen on, given the current interfaces.
    pub fn endpoints(&self, ifaces: &[Interface]) -> Vec<Endpoint> {
        if self.all {
            // The wildcards cover loopback, and would collide with it.
            return vec![Endpoint { addr: ANY4, kind: Kind::All }, Endpoint { addr: ANY6, kind: Kind::All }];
        }
        let mut out = vec![Endpoint { addr: LOOP4, kind: Kind::Local }, Endpoint { addr: LOOP6, kind: Kind::Local }];
        let mut add = |addr, kind| {
            if !out.iter().any(|e| e.addr == addr) {
                out.push(Endpoint { addr, kind });
            }
        };
        for (addr, kind) in ifaces.iter().flat_map(Interface::classified) {
            if (kind == Kind::Tailscale && self.tailscale) || (kind == Kind::Lan && self.lan) {
                add(addr, kind);
            }
        }
        self.ips.iter().for_each(|ip| add(*ip, Kind::Custom));
        out
    }

    /// Whether a connection that arrived at `local` could still be made under
    /// this mode. Saving a mode it could not be made under locks the person
    /// saving it out.
    pub fn keeps(&self, local: IpAddr) -> bool {
        let local = local.to_canonical();
        self.all
            || local.is_loopback()
            || self.ips.contains(&local)
            || (is_tailscale(local) && self.tailscale)
            || (is_lan(local) && self.lan)
    }
}

/// The canonical spelling, which parse reads back unchanged.
impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if self.all {
            return f.write_str("all");
        }
        let mut parts = Vec::new();
        if self.lan {
            parts.push("lan".to_string());
        }
        if self.tailscale {
            parts.push("tailscale".to_string());
        }
        parts.extend(self.ips.iter().map(IpAddr::to_string));
        f.write_str(if parts.is_empty() { "local".into() } else { parts.join(",") }.as_str())
    }
}

/// Labels an address for the startup banner and the dashboard. In the order
/// they are listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Local,
    Tailscale,
    Lan,
    Custom,
    Other,
    All,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.pad(match self {
            Kind::Local => "Local",
            Kind::Tailscale => "Tailscale",
            Kind::Lan => "LAN",
            Kind::Custom => "Address",
            Kind::Other | Kind::All => "Other",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Endpoint {
    pub addr: IpAddr,
    pub kind: Kind,
}

/// The part of a network interface that classification needs. Only ones that
/// are up and are not loopback are ever listed.
#[derive(Clone, Debug)]
pub struct Interface {
    pub name: String,
    pub addrs: Vec<IpAddr>,
}

impl Interface {
    fn classified(&self) -> impl Iterator<Item = (IpAddr, Kind)> + '_ {
        self.addrs.iter().filter_map(|a| Some((*a, classify(&self.name, *a)?)))
    }
}

/// Whether an address is in the ranges Tailscale assigns. Decided by address
/// rather than interface name, which differs between platforms.
pub fn is_tailscale(a: IpAddr) -> bool {
    match a {
        IpAddr::V4(a) => a.octets()[0] == 100 && a.octets()[1] & 0xC0 == 64,
        IpAddr::V6(a) => a.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// A private address another machine on the local network could connect to.
/// Link-local ones are left out because they are unusable without a zone, and
/// public ones because they are not "the LAN".
fn is_lan(a: IpAddr) -> bool {
    match a {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => v6.is_unique_local() && !is_tailscale(a),
    }
}

fn is_link_local(a: IpAddr) -> bool {
    match a {
        IpAddr::V4(a) => a.is_link_local(),
        IpAddr::V6(a) => a.is_unicast_link_local(),
    }
}

/// Whether a visitor's address is one the wider internet cannot have.
pub fn is_nearby(a: IpAddr) -> bool {
    let a = a.to_canonical();
    a.is_loopback() || is_tailscale(a) || is_lan(a) || is_link_local(a)
}

/// Interfaces that carry private addresses but are not the LAN: Docker and
/// libvirt bridges, container veths, VPN tunnels, and the Hyper-V switches
/// Windows creates for WSL. Listening there would only expose the dashboard to
/// containers and VMs.
fn is_virtual(name: &str) -> bool {
    const PREFIXES: [&str; 19] = [
        "docker",
        "veth",
        "virbr",
        "vnet",
        "cni",
        "flannel",
        "cali",
        "kube",
        "podman",
        "lxc",
        "lxd",
        "tailscale",
        "tun",
        "tap",
        "wg",
        "zt",
        "vethernet",
        "vmnet",
        "ifb",
    ];
    let n = name.to_lowercase();
    PREFIXES.iter().any(|p| n.starts_with(p))
        // Compose networks are "br-" plus 12 hex digits. A plain "br0" is more
        // likely a real LAN bridge.
        || (n.starts_with("br-") && n.len() == 15)
        || ["virtualbox", "vmware", "hyper-v", "wsl", "loopback pseudo"].iter().any(|s| n.contains(s))
}

fn classify(iface: &str, a: IpAddr) -> Option<Kind> {
    if a.is_loopback() {
        Some(Kind::Local)
    } else if is_tailscale(a) {
        Some(Kind::Tailscale)
    } else if is_virtual(iface) || is_link_local(a) {
        None
    } else if is_lan(a) {
        Some(Kind::Lan)
    } else {
        Some(Kind::Other)
    }
}

/// One address the dashboard can be opened at.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Link {
    pub kind: Kind,
    pub url: String,
}

/// Where the dashboard is reachable, given what it listens on. Loopback
/// collapses into one localhost link, and a wildcard expands into the
/// machine's actual addresses, since 0.0.0.0 is not something you can open.
pub fn links(listening: &[Endpoint], ifaces: impl FnOnce() -> Vec<Interface>, port: u16) -> Vec<Link> {
    let mut eps: Vec<(Kind, IpAddr)> = listening.iter().map(|e| (e.kind, e.addr)).collect();
    if eps.iter().any(|e| e.0 == Kind::All) {
        eps = vec![(Kind::Local, LOOP4)];
        eps.extend(ifaces().iter().flat_map(Interface::classified).map(|(a, k)| (k, a)));
    }
    // IPv4 first within a kind: shorter, and what people type.
    eps.sort_by_key(|(kind, addr)| (*kind, addr.is_ipv6(), *addr));
    let mut out: Vec<Link> = Vec::new();
    for (kind, addr) in eps {
        if kind != Kind::Local {
            out.push(Link { kind, url: url(addr, port) });
        } else if out.is_empty() {
            out.push(Link { kind, url: format!("http://localhost:{port}") });
        }
    }
    out
}

pub fn url(addr: IpAddr, port: u16) -> String {
    format!("http://{}", SocketAddr::new(addr, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, addrs: &[&str]) -> Interface {
        Interface { name: name.into(), addrs: addrs.iter().map(|a| a.parse().unwrap()).collect() }
    }

    fn host() -> Vec<Interface> {
        vec![
            iface("enp1s0", &["192.168.1.10", "fe80::1", "fd00::10", "203.0.113.5"]),
            iface("tailscale0", &["100.101.102.103", "fd7a:115c:a1e0::1"]),
            iface("br-0123456789ab", &["172.18.0.1"]),
            iface("docker0", &["172.17.0.1"]),
            iface("br0", &["10.0.0.2"]),
        ]
    }

    #[test]
    fn modes_parse_and_print_canonically() {
        for (spec, want) in [
            ("", "local"),
            ("localhost", "local"),
            (" LAN , ts ", "lan,tailscale"),
            ("0.0.0.0", "all"),
            ("[::]", "all"),
            ("lan,all", "all"),
            ("192.168.1.5,lan,192.168.1.5,127.0.0.1", "lan,192.168.1.5"),
            ("[fd00::1]", "fd00::1"),
        ] {
            let m = Mode::parse(spec).unwrap();
            assert_eq!(m.to_string(), want, "{spec:?}");
            assert_eq!(Mode::parse(want).unwrap().to_string(), want);
        }
        assert!(Mode::parse("lan,wat").is_err());
    }

    #[test]
    fn endpoints_leave_out_containers_and_public_addresses() {
        let at = |spec: &str| -> Vec<String> {
            Mode::parse(spec).unwrap().endpoints(&host()).iter().map(|e| e.addr.to_string()).collect()
        };
        assert_eq!(at("local"), ["127.0.0.1", "::1"]);
        assert_eq!(at("lan"), ["127.0.0.1", "::1", "192.168.1.10", "fd00::10", "10.0.0.2"]);
        assert_eq!(at("tailscale"), ["127.0.0.1", "::1", "100.101.102.103", "fd7a:115c:a1e0::1"]);
        assert_eq!(at("lan,192.168.1.10").len(), 5, "listed once");
        assert_eq!(at("all"), ["0.0.0.0", "::"]);
    }

    #[test]
    fn links_open_in_a_browser() {
        let urls = |spec: &str| -> Vec<String> {
            let eps = Mode::parse(spec).unwrap().endpoints(&host());
            links(&eps, host, 8100).into_iter().map(|l| l.url).collect()
        };
        assert_eq!(urls("local"), ["http://localhost:8100"]);
        assert_eq!(
            urls("all"),
            [
                "http://localhost:8100",
                "http://100.101.102.103:8100",
                "http://[fd7a:115c:a1e0::1]:8100",
                "http://10.0.0.2:8100",
                "http://192.168.1.10:8100",
                "http://[fd00::10]:8100",
                "http://203.0.113.5:8100"
            ]
        );
    }

    #[test]
    fn a_mode_knows_whom_it_would_lock_out() {
        let keeps = |spec: &str, local: &str| Mode::parse(spec).unwrap().keeps(local.parse().unwrap());
        assert!(keeps("local", "127.0.0.1") && keeps("local", "::ffff:127.0.0.1"));
        assert!(!keeps("local", "192.168.1.10") && keeps("lan", "192.168.1.10"));
        assert!(!keeps("lan", "100.101.102.103") && keeps("tailscale", "100.101.102.103"));
        assert!(keeps("192.168.1.10", "192.168.1.10") && keeps("all", "203.0.113.5"));
    }

    #[test]
    fn nearby_is_never_the_internet() {
        for (a, want) in [
            ("127.0.0.1", true),
            ("192.168.1.4", true),
            ("::ffff:10.0.0.1", true),
            ("100.64.0.1", true),
            ("fe80::1", true),
            ("100.128.0.1", false),
            ("8.8.8.8", false),
            ("2001:db8::1", false),
        ] {
            assert_eq!(is_nearby(a.parse().unwrap()), want, "{a}");
        }
    }
}
