//! Keeps an account of the containers on this machine.
//!
//! The daemon is asked for everything once, and from then on tells what
//! changes: it keeps a stream of events, and a container is only looked at
//! again after something happened to it. Between events a reading costs the
//! daemon nothing at all, because what each container uses is read from the
//! kernel (see usage.rs).

mod api;
mod usage;
mod words;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use api::{Address, Conn, Error, Events};
use usage::{Stats, Usage};

/// The newest API version this was written against. Everything it reads has
/// been stable for years, so an older daemon's own version does as well.
const NEWEST_API: (u32, u32) = (1, 54);

/// A machine without Docker should not pay for a failed connection every few
/// seconds; one whose daemon is restarting should show it back soon.
const RETRY_ABSENT: Duration = Duration::from_secs(60);
const RETRY_LOST: Duration = Duration::from_secs(10);

/// How long one answer may take. A daemon that accepts connections and then
/// hangs costs the page its container list, not its CPU and memory too.
const PATIENCE: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 5000 });

/// The list is taken again now and then, in case an event got lost.
const RELIST: Duration = Duration::from_secs(3600);
/// The count of failed health checks goes up without an event.
const RECOUNT: Duration = Duration::from_secs(60);
/// A container the daemon could not describe is asked about again, though not
/// soon: one it hangs over costs a reading all of PATIENCE.
const RETRY_FAILED: Duration = Duration::from_secs(300);

/* ── wire payload ───────────────────────────────────────────────────────── */

/// The field names are the contract with web/app.js and with the records in
/// the history. `unavailable` means no daemon could be reached at all, which
/// the page shows as "not detected" rather than as an error.
#[derive(Serialize, Clone, Debug, Default)]
pub struct Report {
    pub containers: Vec<Container>,
    pub running: usize,
    pub total: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(skip_serializing_if = "is_false")]
    pub unavailable: bool,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub full_name: String,
    pub project: String,
    pub state: String,
    pub status: String,
    pub health: Option<&'static str>,
    /// A running container whose figures are unknown rather than zero.
    #[serde(skip_serializing_if = "is_false")]
    pub no_stats: bool,
    /// 100 is one whole core, the scale `docker stats` uses.
    pub cpu: f64,
    pub mem_used: u64,
    pub mem_limit: u64,
    pub mem_percent: f64,
    /// Null when it shares somebody else's network.
    pub net: Option<Net>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<Port>,
    #[serde(skip_serializing_if = "is_zero")]
    pub restarts: u64,
    #[serde(skip_serializing_if = "is_false")]
    pub oom_killed: bool,
    /// Failed health checks in a row, for a container that is unhealthy.
    #[serde(skip_serializing_if = "is_zero")]
    pub failing: u64,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
pub struct Net {
    pub rx: u64,
    pub tx: u64,
    pub rx_rate: u64,
    pub tx_rate: u64,
}

/// One mapping. `public` is 0 for a port that is only exposed inside Docker's
/// own networks. `ip` is only there when it is bound to a particular address:
/// a wildcard tells the browser nothing it does not already know.
#[derive(Serialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Port {
    pub public: u16,
    pub private: u16,
    pub r#type: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ip: String,
}

impl Container {
    fn named(id: &str, name: &str, labels: Option<&Labels>) -> Container {
        // Runtipi names containers <project>-<service>-1, so at phone width
        // three Immich containers all truncate to the same thing. The Compose
        // label has the service's name on its own.
        let full_name = name.trim_start_matches('/').to_string();
        let (service, project) = labels.map_or(("", ""), |l| (&l.service, &l.project));
        Container {
            id: id.chars().take(12).collect(),
            name: if service.is_empty() { full_name.clone() } else { service.into() },
            full_name,
            project: project.into(),
            ..Container::default()
        }
    }
}

fn is_false(b: &bool) -> bool {
    !b
}
fn is_zero(n: &u64) -> bool {
    *n == 0
}

/* ── what the daemon says ───────────────────────────────────────────────── */

/// GET /containers/json. Only the ID is needed, but it is all there is to show
/// of a container until it has been described, or when it cannot be.
#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct Listed {
    id: String,
    names: Option<Vec<String>>,
    state: String,
    status: String,
    labels: Option<Labels>,
}

/// GET /containers/{id}/json. State.Error and what a health check printed are
/// deliberately left out: there is no login, and a check that fetches a URL
/// can print one with a token in it.
#[derive(Deserialize, Default, Debug)]
#[serde(rename_all = "PascalCase", default)]
struct Details {
    name: String,
    state: State,
    restart_count: u64,
    config: ConfigPart,
    host_config: HostPart,
    network_settings: NetworkPart,
}

#[derive(Deserialize, Default, Debug)]
#[serde(rename_all = "PascalCase", default)]
pub struct State {
    status: String,
    pid: i64,
    exit_code: i64,
    #[serde(rename = "OOMKilled")]
    oom_killed: bool,
    started_at: String,
    finished_at: String,
    health: Option<Health>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(rename_all = "PascalCase", default)]
pub struct Health {
    status: String,
    failing_streak: u64,
}

#[derive(Deserialize, Default, Debug)]
#[serde(rename_all = "PascalCase", default)]
struct ConfigPart {
    labels: Option<Labels>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default)]
struct Labels {
    #[serde(rename = "com.docker.compose.service")]
    service: String,
    #[serde(rename = "com.docker.compose.project")]
    project: String,
}

#[derive(Deserialize, Default, Debug)]
#[serde(rename_all = "PascalCase", default)]
struct HostPart {
    network_mode: String,
    memory: u64,
}

#[derive(Deserialize, Default, Debug)]
#[serde(rename_all = "PascalCase", default)]
struct NetworkPart {
    ports: Option<BTreeMap<String, Option<Vec<Binding>>>>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(rename_all = "PascalCase", default)]
struct Binding {
    host_ip: String,
    host_port: String,
}

/* ── the account ────────────────────────────────────────────────────────── */

/// One container: what the daemon said of it, and what it had used when last
/// looked at.
#[derive(Default)]
struct Entry {
    details: Details,
    /// The parts of the reading that only change along with the details, or
    /// what the list says while there are none.
    row: Container,
    described: bool,
    looked_at: Option<Instant>,
    /// The last time it was looked at nothing came of it.
    failed: bool,
    #[cfg(target_os = "linux")]
    books: Option<usage::Books>,
    last: Option<(Instant, Usage)>,
}

/// By container ID. None is a container that could not be measured.
type Used = BTreeMap<String, Option<(Instant, Usage)>>;

struct Session {
    address: Address,
    conn: Conn,
    events: Events,
    version: String,
    containers: BTreeMap<String, Entry>,
    /// Containers something happened to.
    changed: BTreeSet<String>,
    listed_at: Instant,
}

/// What there is on this machine to be used.
#[derive(Clone, Copy, Default)]
pub struct Machine {
    pub cores: usize,
    pub memory: u64,
}

pub struct Client {
    host: String,
    host_root: String,
    parallel: usize,
    address: Result<Address, String>,
    session: Option<Session>,
    /// An answer to repeat until a given time, while there is no daemon.
    held: Option<(Instant, Report)>,
    seen: bool,
}

impl Client {
    pub fn new(host: &str, host_root: &str, parallel: usize) -> Client {
        Client {
            host: host.into(),
            host_root: host_root.into(),
            parallel,
            address: Address::parse(host),
            session: None,
            held: None,
            seen: false,
        }
    }

    /// Lets go of the daemon while nobody needs to know.
    pub fn rest(&mut self) {
        self.session = None;
    }

    /// `machine` is every container's limit unless it has one of its own.
    pub fn sample(&mut self, machine: Machine) -> Report {
        if let Some((until, report)) = &self.held {
            if Instant::now() < *until {
                return report.clone();
            }
            self.held = None;
        }
        match self.try_sample(machine) {
            Ok(report) => report,
            Err(e) => {
                self.session = None;
                let mut report = Report::default();
                let mut wait = Some(RETRY_LOST);
                report.error = match e {
                    Error::Denied => {
                        wait = Some(RETRY_ABSENT);
                        format!(
                            "No permission to use Docker at {}. Add the user kanshi runs as to the docker group, \
                             then restart kanshi.",
                            self.host
                        )
                    }
                    Error::Absent(why) => {
                        report.unavailable = true;
                        if !self.seen {
                            wait = Some(RETRY_ABSENT);
                        }
                        format!("Docker failed: {why}")
                    }
                    Error::Timeout => "Docker did not answer in time.".into(),
                    Error::Status(code, why) => format!("Docker failed: {why} ({code})"),
                    Error::Garbled(why) => format!("Docker failed: {why}"),
                    Error::Broken(why) => {
                        wait = None;
                        format!("Docker failed: {why}")
                    }
                };
                self.held = wait.map(|w| (Instant::now() + w, report.clone()));
                report
            }
        }
    }

    fn try_sample(&mut self, machine: Machine) -> Result<Report, Error> {
        let address = self.address.clone().map_err(Error::Absent)?;
        // A daemon that restarted since the last reading ends the event
        // stream; everything is asked for anew at once.
        if let Some(s) = &mut self.session
            && s.catch_up().is_err()
        {
            self.session = None;
        }
        let s = match &mut self.session {
            Some(s) => s,
            None => {
                self.session = Some(Session::open(&address)?);
                self.seen = true;
                self.session.as_mut().unwrap()
            }
        };
        s.look_at_changed(&self.host_root)?;
        let used = s.usage(self.parallel);
        Ok(s.report(used, machine))
    }
}

impl Session {
    fn open(address: &Address) -> Result<Session, Error> {
        let deadline = || Instant::now() + PATIENCE;
        let mut conn = Conn::open(address, deadline())?;
        let theirs = conn.api_version(deadline())?.unwrap_or_else(|| "1.41".into());
        let number = |v: &str| v.split_once('.').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)));
        let mut version = theirs.clone();
        if number(&theirs).is_some_and(|v: (u32, u32)| v > NEWEST_API) {
            version = format!("{}.{}", NEWEST_API.0, NEWEST_API.1);
        }
        // Listening starts before the list is taken, so nothing can happen
        // unnoticed in between.
        let events = match Events::open(address, &version, deadline()) {
            // A daemon that has dropped support for this version says so.
            Err(Error::Status(400, _)) if version != theirs => {
                version = theirs;
                Events::open(address, &version, deadline())
            }
            r => r,
        }?;
        let mut s = Session {
            address: address.clone(),
            conn,
            events,
            version,
            containers: BTreeMap::new(),
            changed: BTreeSet::new(),
            listed_at: Instant::now(),
        };
        s.list()?;
        Ok(s)
    }

    /// Finds out which containers there are. This is the one expensive
    /// question — the daemon looks up the image of every container for it — so
    /// it is asked once per connection, and then only hourly.
    fn list(&mut self) -> Result<(), Error> {
        let path = format!("/v{}/containers/json?all=true", self.version);
        // Slow on a busy machine with many containers, and rare.
        let list: Vec<Listed> = self.ask(&path, 3 * PATIENCE)?;
        let mut before = std::mem::take(&mut self.containers);
        for c in list {
            let id = c.id.clone();
            let old = before.remove(&id);
            let failed = old.as_ref().filter(|e| e.failed).and_then(|e| e.looked_at);
            let entry = match old {
                Some(e) if e.described && (failed.is_none() || e.row.state == c.state) => e,
                _ => {
                    if failed.is_none() {
                        self.changed.insert(id.clone());
                    }
                    Entry { failed: failed.is_some(), looked_at: failed, ..Entry::listed(c) }
                }
            };
            self.containers.insert(id, entry);
        }
        self.listed_at = Instant::now();
        Ok(())
    }

    /// Asks one question. A connection that was closed while there was nothing
    /// to ask, as a proxy in between does, is opened again.
    fn ask<T: DeserializeOwned>(&mut self, path: &str, patience: Duration) -> Result<T, Error> {
        match self.conn.get(path, Instant::now() + patience) {
            Err(Error::Broken(_)) => {
                self.conn = Conn::open(&self.address, Instant::now() + PATIENCE)?;
                self.conn.get(path, Instant::now() + patience)
            }
            r => r,
        }
    }

    /// Takes note of what happened since the last reading.
    fn catch_up(&mut self) -> Result<(), Error> {
        for e in self.events.drain()? {
            if e.action == "destroy" {
                self.containers.remove(&e.actor.id);
                self.changed.remove(&e.actor.id);
            } else {
                self.changed.insert(e.actor.id);
            }
        }
        for (id, c) in &self.containers {
            let every = if c.failed { RETRY_FAILED } else { RECOUNT };
            let stale = c.looked_at.is_none_or(|t| t.elapsed() >= every);
            if stale && (c.failed || c.details.state.health() == Some("unhealthy")) {
                self.changed.insert(id.clone());
            }
        }
        if self.listed_at.elapsed() >= RELIST {
            self.list()?;
        }
        Ok(())
    }

    /// Asks for the details of every container something happened to. When that
    /// takes long, the rest is left for the next reading.
    fn look_at_changed(&mut self, host_root: &str) -> Result<(), Error> {
        let start = Instant::now();
        let mut failed = false;
        while let Some(id) = self.changed.first().filter(|_| start.elapsed() < PATIENCE / 2).cloned() {
            let path = format!("/v{}/containers/{id}/json", self.version);
            let answer = self.ask::<Details>(&path, PATIENCE);
            self.changed.remove(&id);
            // One the daemon cannot describe must not hide the others.
            let lost = match answer {
                Ok(details) => {
                    self.containers.entry(id.clone()).or_default().update(&id, details, host_root);
                    continue;
                }
                // Gone in the meantime.
                Err(Error::Status(404, _)) => {
                    self.containers.remove(&id);
                    continue;
                }
                Err(Error::Status(..) | Error::Garbled(_)) => false,
                Err(Error::Timeout | Error::Broken(_)) => true,
                Err(e) => return Err(e),
            };
            let c = self.containers.entry(id).or_default();
            (c.failed, c.looked_at) = (true, Some(Instant::now()));
            failed = true;
            // It hangs over this one, or hangs up. As long as it answers
            // anything else that says nothing about the others.
            if lost {
                self.conn = Conn::open(&self.address, Instant::now() + PATIENCE)?;
                self.conn.api_version(Instant::now() + PATIENCE)?;
                break;
            }
        }
        // What the list says of those is all there is to show.
        if failed { self.list() } else { Ok(()) }
    }

    /// What every running container has used so far, in the order they are
    /// kept in.
    fn usage(&mut self, parallel: usize) -> Used {
        let mut out = BTreeMap::new();
        let mut ask = Vec::new();
        for (id, c) in self.containers.iter().filter(|(_, c)| c.details.state.status == "running") {
            #[cfg(target_os = "linux")]
            if let Some(b) = &c.books {
                let used = b.read().map(|u| (Instant::now(), u));
                if used.is_none() && !c.failed {
                    // It stopped a moment ago; the event is on its way.
                    self.changed.insert(id.clone());
                }
                out.insert(id.clone(), used);
                continue;
            }
            let _ = c;
            ask.push(id.clone());
        }
        // The daemon takes a while over each, so several are asked for at a
        // time.
        let mut conns: Vec<Conn> = Vec::new();
        for ids in ask.chunks(parallel.max(1)) {
            let deadline = Instant::now() + PATIENCE;
            while conns.len() < ids.len() {
                match Conn::open(&self.address, deadline) {
                    Ok(c) => conns.push(c),
                    Err(_) => return out,
                }
            }
            let stats = |id| format!("/v{}/containers/{id}/stats?stream=false&one-shot=true", self.version);
            let sent: Vec<bool> =
                ids.iter().zip(&mut conns).map(|(id, c)| c.send(&stats(id), deadline).is_ok()).collect();
            for ((id, c), sent) in ids.iter().zip(&mut conns).zip(sent) {
                // One it never answers for must not cost the others theirs.
                let deadline = deadline.max(Instant::now() + PATIENCE / 100);
                let used = if sent { c.receive::<Stats>(deadline).ok() } else { None };
                out.insert(id.clone(), used.map(|s| (Instant::now(), s.usage())));
            }
            // An answer that is still to come must not be taken for the next.
            if ids.iter().any(|id| out[id].is_none()) {
                conns.clear();
            }
        }
        out
    }

    fn report(&mut self, mut used: Used, machine: Machine) -> Report {
        let now = crate::vitals::unix_time() as i64;
        let mut out: Vec<Container> = Vec::with_capacity(self.containers.len());
        for (id, c) in &mut self.containers {
            let mut row = c.row.clone();
            if c.described {
                row.status = c.details.state.status(now);
            }
            if row.state == "running" {
                c.measure(&mut row, used.remove(id).flatten(), machine);
            } else {
                c.last = None;
            }
            out.push(row);
        }
        let running = out.iter().filter(|c| c.state == "running").count();
        out.sort_by(|a, b| {
            let key = |c: &Container| c.state != "running";
            key(a).cmp(&key(b)).then_with(|| a.name.cmp(&b.name)).then_with(|| a.id.cmp(&b.id))
        });
        Report { running, total: out.len(), containers: out, ..Report::default() }
    }
}

impl Entry {
    /// What the list says of a container.
    fn listed(c: Listed) -> Entry {
        let name = c.names.unwrap_or_default().into_iter().next().unwrap_or_default();
        let row = Container { state: c.state, status: c.status, ..Container::named(&c.id, &name, c.labels.as_ref()) };
        Entry { row, ..Entry::default() }
    }

    fn update(&mut self, id: &str, d: Details, host_root: &str) {
        let health = d.state.health();
        self.row = Container {
            state: d.state.status.clone(),
            health,
            ports: ports(&d.network_settings),
            restarts: d.restart_count,
            oom_killed: d.state.oom_killed,
            failing: match (&d.state.health, health) {
                (Some(h), Some("unhealthy")) => h.failing_streak,
                _ => 0,
            },
            ..Container::named(id, &d.name, d.config.labels.as_ref())
        };
        #[cfg(target_os = "linux")]
        if d.state.pid != self.details.state.pid || self.books.is_none() {
            let shared = matches!(d.host_config.network_mode.as_str(), "host" | "none")
                || d.host_config.network_mode.starts_with("container:");
            let running = d.state.status == "running" && d.state.pid > 0;
            self.books = running.then(|| usage::Books::find(host_root, id, d.state.pid, !shared)).flatten();
        }
        let _ = host_root;
        self.details = d;
        self.looked_at = Some(Instant::now());
        (self.described, self.failed) = (true, false);
    }

    /// Fills in the figures. Rates cover the time since the last reading; the
    /// first one of a container, and the first after it restarted and its
    /// counters with it, have nothing to compare against and read zero.
    fn measure(&mut self, row: &mut Container, used: Option<(Instant, Usage)>, machine: Machine) {
        let Some((at, u)) = used else {
            row.no_stats = true;
            self.last = None;
            return;
        };
        let last = self.last.filter(|(t, _)| at > *t);
        let dt = last.map_or(1.0, |(t, _)| (at - t).as_secs_f64());
        let grown = |now: Option<u64>, then: fn(&Usage) -> Option<u64>| {
            let then = last.and_then(|(_, u)| then(&u))?;
            Some(now?.saturating_sub(then) as f64 / dt)
        };
        let cpu = grown(u.cpu_ns, |u| u.cpu_ns).unwrap_or(0.0) / 1e9;
        row.cpu = round2(cpu.min(u.cores.map_or(machine.cores, |c| c as usize) as f64) * 100.0);
        row.mem_used = u.memory;
        row.mem_limit = u.limit.unwrap_or(match self.details.host_config.memory {
            0 => machine.memory,
            limit => limit.min(machine.memory),
        });
        if row.mem_limit > 0 {
            row.mem_percent = round2(u.memory as f64 / row.mem_limit as f64 * 100.0);
        }
        row.net = u.net.map(|(rx, tx)| Net {
            rx,
            tx,
            rx_rate: grown(Some(rx), |u| u.net.map(|n| n.0)).unwrap_or(0.0) as u64,
            tx_rate: grown(Some(tx), |u| u.net.map(|n| n.1)).unwrap_or(0.0) as u64,
        });
        self.last = Some((at, u));
    }
}

/// A dual-stack mapping shows up twice, on 0.0.0.0 and on ::, for what is one
/// mapping to anybody reading the page, so they are folded together. The
/// address is kept only when no binding is a wildcard.
fn ports(n: &NetworkPart) -> Vec<Port> {
    let mut out: Vec<Port> = Vec::new();
    for (spec, bindings) in n.ports.iter().flatten() {
        let (private, kind) = spec.split_once('/').unwrap_or((spec, "tcp"));
        let Ok(private) = private.parse::<u16>() else { continue };
        let mut add = |public: u16, ip: &str| {
            let ip = if matches!(ip, "0.0.0.0" | "::" | "[::]") { "" } else { ip };
            match out.iter_mut().find(|p| p.public == public && p.private == private && p.r#type == kind) {
                Some(p) if ip.is_empty() => p.ip.clear(),
                Some(_) => {}
                None => out.push(Port { public, private, r#type: kind.into(), ip: ip.into() }),
            }
        };
        match bindings.as_deref() {
            None | Some([]) => add(0, ""),
            Some(list) => list.iter().for_each(|b| add(b.host_port.parse().unwrap_or(0), &b.host_ip)),
        }
    }
    // Published ports first: those are the ones that can be clicked.
    out.sort_by(|a, b| (a.public == 0).cmp(&(b.public == 0)).then_with(|| a.cmp(b)));
    out
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests;
