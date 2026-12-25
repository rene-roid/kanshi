//! Answers what the page asks, and puts the other parts together.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use std::{env, process, thread};

use serde::{Deserialize, Serialize};

use crate::access::{self, Link, Mode};
use crate::config::{self, Config, Editors, Settings, Source};
use crate::http::{Reply, Request, Response};
use crate::listen::Handle;
use crate::live::{History, Live};
use crate::roots::Resolver;
use crate::storage::Scanner;
use crate::stream::Joiner;
use crate::sys::{self, lock};
use crate::vitals::unix_time;
use crate::{assets, history, log};

pub struct Server {
    version: &'static str,
    cfg: Config,
    /// This machine's name, in lower case.
    hostname: String,
    listeners: Handle,
    live: Live,
    /// Held while settings change, so two changes never mix.
    changing: Mutex<()>,
    saves: OnceLock<bool>,
}

/// How a request was addressed.
#[derive(Clone, Copy, PartialEq)]
enum Host {
    /// By this machine's address, or a name that only means it locally.
    Own,
    /// By a name listed in KANSHI_ALLOWED_HOSTS, which is what a proxy uses.
    Listed,
}

impl Server {
    pub fn new(cfg: Config, version: &'static str, listeners: Handle) -> Arc<Server> {
        cfg.warnings.iter().for_each(|w| log!("warning: {w}"));
        if let Some(file) = &cfg.dashboard_file {
            config::remove_leftovers(file);
        }
        let roots = Arc::new(Resolver::new(cfg.storage_roots.clone(), cfg.host_root.clone()));
        let scanner = Arc::new(Scanner::new(&cfg, roots.clone()));
        let history = open_history(&cfg, cfg.settings.history_days);
        if let Some(e) = &history.error {
            // It is an extra, so it costs the timeline and not the dashboard.
            log!("history is off: {e}");
        }
        let live = Live::new(cfg.settings.clone(), history, cfg.history_interval, cfg.idle_timeout, scanner);
        let server = Arc::new(Server {
            version,
            hostname: sys::hostname().to_lowercase(),
            listeners,
            live,
            changing: Mutex::default(),
            saves: OnceLock::new(),
            cfg,
        });
        let me = server.clone();
        let run = move || {
            // Without this thread the page would sit there with old figures and
            // everything looking well. Better to be started again.
            struct Vital;
            impl Drop for Vital {
                fn drop(&mut self) {
                    if thread::panicking() {
                        process::exit(101);
                    }
                }
            }
            let _vital = Vital;
            me.live.run(roots, &me.cfg.docker_host, me.cfg.docker_concurrency);
        };
        if let Err(e) = thread::Builder::new().name("live".into()).spawn(run) {
            log!("cannot start: {e}");
            process::exit(1);
        }
        server
    }

    /// Saves what is only in memory. Whatever else is still going on ends with
    /// the process.
    pub fn stop(&self) {
        self.live.stop();
        self.live.scanner.close();
        lock(&self.live.history).store = None;
    }

    pub fn handle(self: &Arc<Self>, req: &Request) -> Reply {
        let Some(host) = self.host(req.header("host")) else {
            let host = req.header("host");
            return Response::error(
                403,
                format!(
                    "kanshi does not answer to {host}. Open it by IP address or by this machine's name, \
                     or add the name to KANSHI_ALLOWED_HOSTS."
                ),
            )
            .into();
        };
        let answer = match &req.method[..] {
            "GET" | "HEAD" if req.path == "/api/stream" => return self.stream(req),
            "GET" | "HEAD" => self.get(req, host),
            "POST" => self.post(req, host),
            _ => Some(Response::error(405, "Method Not Allowed")),
        };
        answer.unwrap_or_else(|| Response::error(404, "404 page not found")).into()
    }

    fn get(&self, req: &Request, host: Host) -> Option<Response> {
        let dev = self.cfg.web_dir.as_deref();
        let scanner = &self.live.scanner;
        Some(match &req.path[..] {
            "/" => assets::serve(req, dev, "index.html"),
            "/healthz" => Response::raw_json(req, b"{\"ok\":true}".to_vec()),
            "/api/vitals" => match self.live.frame() {
                Some(f) => Response::json(req, &f.vitals),
                None => Response::error(503, "no reading could be taken"),
            },
            "/api/containers" => match self.live.frame() {
                Some(f) => Response::json(req, &f.docker),
                None => Response::error(503, "no reading could be taken"),
            },
            "/api/storage" => Response::json(req, &scanner.snapshot()),
            "/api/storage/dir" => match req.number("root") {
                None => Response::error(400, "bad root"),
                Some(root) => match scanner.list(root, &req.param("path")) {
                    Some(l) => Response::json(req, &l),
                    None => Response::error(404, "no such root"),
                },
            },
            "/api/config" => {
                let (config, poll) = (&self.cfg, lock(&self.live.settings).poll);
                Response::json(
                    req,
                    &serde_json::json!({
                        "version": self.version,
                        "os": env::consts::OS,
                        "poll_interval": poll.as_secs_f64(),
                        "storage_interval": config.storage_interval.as_secs_f64(),
                        "tree_depth": config.tree_depth,
                    }),
                )
            }
            "/api/settings" => Response::json(req, &self.settings(req, host, None)),
            "/api/access" => Response::json(req, &self.settings(req, host, None).access),
            "/api/history" => Response::json(req, &self.timeline(req)),
            "/api/history/at" => self.moment(req),
            path => assets::serve(req, dev, path.strip_prefix("/static/")?),
        })
    }

    fn post(&self, req: &Request, host: Host) -> Option<Response> {
        // No form or picture on some other site can set a header, and a script
        // there that tries is stopped by its browser, which asks first and is
        // never told yes.
        if !from_the_page(req) {
            return Some(Response::error(403, "forbidden"));
        }
        let changes = |parse: fn(&[u8]) -> serde_json::Result<Changes>| match parse(&req.body) {
            Ok(changes) => self.change(req, host, changes),
            Err(e) => Err(Response::error(400, format!("bad request: {e}"))),
        };
        Some(match &req.path[..] {
            "/api/storage/rescan" => match req.number("root") {
                None => Response::error(400, "bad root"),
                Some(root) => match self.live.scanner.rescan(root, &req.param("path")) {
                    Some(status) => Response::json(req, &status),
                    None => Response::error(404, "no such root"),
                },
            },
            "/api/settings" => match changes(|b| serde_json::from_slice(b)) {
                Ok(note) => Response::json(req, &self.settings(req, host, note)),
                Err(r) => r,
            },
            // One setting at a time, for scripts.
            "/api/access" => match changes(access_only) {
                Ok(note) => Response::json(req, &self.settings(req, host, note).access),
                Err(r) => r,
            },
            "/api/history" => match changes(history_only) {
                Ok(_) => Response::json(req, &self.timeline(req)),
                Err(r) => r,
            },
            _ => return None,
        })
    }

    fn stream(self: &Arc<Self>, req: &Request) -> Reply {
        if req.method == "HEAD" {
            return Response::new(200, "text/event-stream", &[][..]).into();
        }
        if !self.live.has_room() {
            return Response::error(503, "too many open dashboards; close one and reload").into();
        }
        let (me, gzip) = (self.clone(), req.accepts_gzip());
        Reply::Take(Box::new(move |conn| me.live.join(Joiner { conn, gzip })))
    }
}

fn access_only(body: &[u8]) -> serde_json::Result<Changes> {
    #[derive(Deserialize)]
    struct Body {
        mode: String,
        #[serde(default)]
        force: bool,
    }
    serde_json::from_slice(body).map(|b: Body| Changes { access: Some(b.mode), force: b.force, ..Changes::default() })
}

fn history_only(body: &[u8]) -> serde_json::Result<Changes> {
    #[derive(Deserialize)]
    struct Body {
        days: f64,
    }
    serde_json::from_slice(body).map(|b: Body| Changes { history_days: Some(b.days), ..Changes::default() })
}

/* ── who is asking ──────────────────────────────────────────────────────── */

/// What a home router or mDNS puts after a machine's name. Nobody outside the
/// network can have those lead anywhere.
const LOCAL_SUFFIXES: [&str; 6] = ["", ".local", ".lan", ".home", ".home.arpa", ".internal"];

/// What proxies add to the requests they pass on. The address one comes from
/// is then the proxy's, and says nothing about who asked.
const PROXY_HEADERS: [&str; 8] = [
    "x-forwarded-for",
    "x-forwarded-proto",
    "x-forwarded-host",
    "forwarded",
    "x-real-ip",
    "via",
    "cf-connecting-ip",
    "tailscale-user-login",
];

fn host_name(host: &str) -> String {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) && !name.ends_with(':') => name,
        _ => host,
    };
    let name = name.trim_start_matches('[').trim_end_matches(']');
    name.strip_suffix('.').unwrap_or(name).to_lowercase()
}

fn from_the_page(req: &Request) -> bool {
    let origin = req.header("origin");
    let host = origin.split_once("://").map_or("", |(_, host)| host);
    req.header("x-kanshi") == "1" && (origin.is_empty() || host.eq_ignore_ascii_case(req.header("host")))
}

impl Server {
    /// Which of this machine's names a request was sent to, or None for one
    /// that is not. There is no login, so a hostile page could otherwise point
    /// a name of its own at this machine and read everything the dashboard
    /// shows, file names included, as if it were the dashboard.
    fn host(&self, host: &str) -> Option<Host> {
        let name = host_name(host);
        let own = name.parse::<std::net::IpAddr>().is_ok()
            || name == "localhost"
            || name.ends_with(".localhost")
            // Only means anything inside a tailnet.
            || name.ends_with(".ts.net")
            || !self.hostname.is_empty()
                && name.strip_prefix(&self.hostname).is_some_and(|rest| LOCAL_SUFFIXES.contains(&rest));
        if own {
            return Some(Host::Own);
        }
        self.cfg.allowed_hosts.iter().any(|a| a.eq_ignore_ascii_case(&name)).then_some(Host::Listed)
    }

    /// Whether whoever sent this may change settings, or why not.
    fn may_change(&self, req: &Request, host: Host) -> Result<(), &'static str> {
        let peer = req.peer.map(|p| p.to_canonical());
        // Not every proxy adds a header. nginx does not unless told to, but for
        // years it spoke HTTP/1.0, which no browser has in decades.
        let direct = host == Host::Own && !req.http_1_0 && PROXY_HEADERS.iter().all(|h| req.header(h).is_empty());
        let here = peer.is_some_and(|p| p.is_loopback());
        match self.cfg.editors {
            Editors::All => Ok(()),
            Editors::Off => Err("Changing settings here is switched off by KANSHI_SETTINGS."),
            Editors::Local if direct && here => Ok(()),
            Editors::Local => {
                Err("KANSHI_SETTINGS only lets this computer change settings. Open the dashboard at localhost.")
            }
            Editors::Network if !direct => {
                Err("Settings cannot be changed through a proxy. Open the dashboard at the machine's own address, \
                 or set KANSHI_SETTINGS=all if the proxy asks for a login.")
            }
            Editors::Network if peer.is_some_and(access::is_nearby) => Ok(()),
            Editors::Network => Err("Settings can only be changed from this network or the tailnet."),
        }
    }
}

/* ── settings ───────────────────────────────────────────────────────────── */

#[derive(Serialize)]
struct SettingsState {
    editable: bool,
    /// Why not, in words the page can show as they are.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// Whether what is changed is still there after a restart.
    saves: bool,
    /// What went wrong saving the change just made.
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    access: AccessState,
    history_days: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    history_error: Option<String>,
    storage_refresh: bool,
    storage_cpu: f64,
    storage_exclude: Vec<String>,
    poll_interval: f64,
}

#[derive(Serialize)]
struct AccessState {
    mode: String,
    source: Source,
    editable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    links: Vec<Link>,
}

/// What a request wants changed. Anything left out stays as it is.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Changes {
    access: Option<String>,
    history_days: Option<f64>,
    storage_refresh: Option<bool>,
    storage_cpu: Option<f64>,
    storage_exclude: Option<Vec<String>>,
    poll_interval: Option<f64>,
    /// Go ahead although it cuts off whoever is asking.
    force: bool,
}

impl Server {
    fn saves(&self) -> bool {
        *self.saves.get_or_init(|| self.cfg.dashboard_file.as_deref().is_some_and(config::writable))
    }

    fn settings(&self, req: &Request, host: Host, note: Option<String>) -> SettingsState {
        let s = lock(&self.live.settings).clone();
        let refused = self.may_change(req, host).err().map(String::from);
        let fixed = (s.access_source == Source::Flag).then(|| "Set with --access when kanshi was started.".to_string());
        let why = refused.clone().or(fixed);
        SettingsState {
            editable: refused.is_none(),
            reason: refused,
            saves: self.saves(),
            note,
            access: AccessState {
                mode: self.listeners.mode().to_string(),
                source: s.access_source,
                editable: why.is_none(),
                reason: why,
                links: self.listeners.links(),
            },
            history_days: s.history_days,
            history_error: lock(&self.live.history).error.clone(),
            storage_refresh: s.storage_refresh,
            storage_cpu: s.storage_cpu,
            storage_exclude: s.storage_exclude,
            poll_interval: s.poll.as_secs_f64(),
        }
    }

    /// Applies changes at once and then saves them. Returns what went wrong
    /// with the saving, if anything did.
    fn change(&self, req: &Request, host: Host, c: Changes) -> Result<Option<String>, Response> {
        if let Err(why) = self.may_change(req, host) {
            return Err(Response::error(403, why));
        }
        let _changing = lock(&self.changing);
        let old = lock(&self.live.settings).clone();
        let mut new = old.clone();
        let mut save: Vec<(&str, String)> = Vec::new();
        let mut listen = None;
        let bad = |why: String| Err(Response::error(400, why));

        if let Some(days) = c.history_days {
            if !(0.0..=config::MAX_HISTORY_DAYS).contains(&days) {
                return bad(format!("history can be kept for 0 to {} days", config::MAX_HISTORY_DAYS));
            }
            new.history_days = days;
            save.push(("KANSHI_HISTORY_DAYS", days.to_string()));
        }
        if let Some(on) = c.storage_refresh {
            new.storage_refresh = on;
            save.push(("KANSHI_STORAGE_REFRESH", if on { "on" } else { "off" }.into()));
        }
        if let Some(cpu) = c.storage_cpu {
            if !(1.0..=100.0).contains(&cpu) {
                return bad("the CPU share must be between 1 and 100 percent".into());
            }
            new.storage_cpu = cpu;
            save.push(("KANSHI_STORAGE_CPU", cpu.to_string()));
        }
        if let Some(poll) = c.poll_interval {
            let (min, max) = config::POLL_RANGE;
            if !(min..=max).contains(&poll) {
                return bad(format!("updates can be {min} to {max} seconds apart"));
            }
            new.poll = Duration::from_secs_f64(poll);
            save.push(("KANSHI_POLL_INTERVAL", poll.to_string()));
        }
        if let Some(folders) = c.storage_exclude {
            let folders: Vec<String> = folders.iter().map(|f| f.trim().to_string()).filter(|f| !f.is_empty()).collect();
            // The setting is one line with commas between the folders.
            if let Some(f) = folders.iter().find(|f| f.contains([',', '\n', '\r', '"']) || !is_full_path(f)) {
                return bad(format!("{f:?} is not the full path of a folder, or has a comma or a quote in it"));
            }
            save.push(("KANSHI_STORAGE_EXCLUDE", folders.join(",")));
            new.storage_exclude = folders;
        }
        if let Some(spec) = c.access {
            let mode = Mode::parse(&spec).map_err(|e| Response::error(400, e))?;
            if old.access_source == Source::Flag {
                return Err(Response::error(409, "the network setting is fixed by --access"));
            }
            if !c.force && !req.local.is_none_or(|a| mode.keeps(a)) {
                let at = req.header("host");
                let why = format!("This would close {at}, the address you have the dashboard open at.");
                let mut r = Response::json(req, &serde_json::json!({ "confirm": why }));
                r.status = 409;
                return Err(r);
            }
            new.access = mode.to_string();
            new.access_source = Source::Dashboard;
            save.push(("KANSHI_ACCESS", new.access.clone()));
            listen = Some(mode);
        }
        if save.is_empty() {
            return Ok(None);
        }

        // First the two that can go wrong, so that either everything is
        // changed or nothing is.
        let days = new.history_days;
        let mut opened = None;
        if days > 0.0 && lock(&self.live.history).store.is_none() && days != old.history_days {
            let h = open_history(&self.cfg, days);
            if let Some(e) = h.error {
                return Err(Response::error(500, format!("could not turn history on: {e}")));
            }
            opened = Some(h);
        }
        if let Some(mode) = listen {
            self.listeners.apply(mode).map_err(|e| Response::error(500, e))?;
        }
        if days != old.history_days {
            let mut h = lock(&self.live.history);
            if let Some(new) = opened {
                *h = new;
            } else if days <= 0.0 {
                // What there is stays on the disk, and is there again when it
                // is turned back on.
                *h = History::default();
            } else if let Some(store) = &mut h.store {
                store.set_days(days, unix_time() as i64);
            }
        }
        *lock(&self.live.settings) = new.clone();
        if (new.storage_cpu, new.storage_refresh) != (old.storage_cpu, old.storage_refresh)
            || new.storage_exclude != old.storage_exclude
        {
            self.live.scanner.configure(&new);
        }
        self.live.changed();
        let what: Vec<String> = save.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let who = req.peer.map_or("?".into(), |p| p.to_string());
        log!("settings changed from the dashboard by {who}: {}", what.join(" "));

        let Some(file) = &self.cfg.dashboard_file else {
            return Ok(Some("Applied, but there is no folder to save it in.".into()));
        };
        Ok(config::save(file, &save).err().map(|e| {
            log!("warning: could not save {}: {e}", file.display());
            format!("Applied, but not saved: {e}")
        }))
    }
}

fn is_full_path(p: &str) -> bool {
    if cfg!(windows) { PathBuf::from(p).is_absolute() } else { p.starts_with('/') }
}

fn open_history(cfg: &Config, days: f64) -> History {
    if days <= 0.0 {
        return History::default();
    }
    let opened = match &cfg.history_dir {
        Some(dir) => history::Store::open(dir, days, unix_time() as i64).map_err(|e| format!("{}: {e}", dir.display())),
        None => Err("there is no folder to keep it in; set KANSHI_HISTORY_DIR".into()),
    };
    match opened {
        Ok(store) => History { store: Some(store), error: None },
        Err(e) => History { store: None, error: Some(e) },
    }
}

/* ── history ────────────────────────────────────────────────────────────── */

#[derive(Serialize)]
struct Timeline {
    enabled: bool,
    days: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// Seconds between records. While a page is open its readings are what is
    /// recorded, so they are no closer together than those.
    interval: f64,
    /// Seconds of it that are kept.
    retention: f64,
    first: i64,
    last: i64,
    points: Vec<history::Point>,
}

impl Server {
    /// CPU and RAM from `from` to `to` in unix seconds, in at most `n` points.
    fn timeline(&self, req: &Request) -> Timeline {
        let Settings { history_days: days, poll, .. } = lock(&self.live.settings).clone();
        let h = lock(&self.live.history);
        let to = req.number("to").unwrap_or(unix_time() as i64);
        let from = req.number("from").unwrap_or(to.saturating_sub(3600));
        let n = req.number("n").unwrap_or(600usize).clamp(10, 4000);
        let (first, last) = h.store.as_ref().and_then(|s| s.span()).unwrap_or_default();
        Timeline {
            enabled: h.store.is_some(),
            days,
            error: h.error.clone(),
            interval: self.cfg.history_interval.max(poll).as_secs_f64(),
            retention: days * 86_400.0,
            first,
            last,
            points: h.store.as_ref().map_or(vec![], |s| s.series(from, to, n)),
        }
    }

    /// One record: the nearest to `t`, or the one before or after it.
    fn moment(&self, req: &Request) -> Response {
        let Some(t) = req.number("t") else { return Response::error(400, "bad t") };
        let h = lock(&self.live.history);
        let Some(store) = &h.store else { return Response::error(404, "history is off") };
        match store.at(t, req.number("dir").unwrap_or(0)) {
            Some((t, frame)) => {
                let body = [format!("{{\"t\":{t},\"frame\":").as_bytes(), &frame, b"}"].concat();
                Response::raw_json(req, body)
            }
            None => Response::error(404, "nothing recorded there"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{IpAddr, TcpStream};

    use serde_json::Value;

    use super::*;
    use crate::config::Flags;
    use crate::listen::Listeners;
    use crate::testing::{TempDir, eventually, free_port};

    struct Bench {
        server: Arc<Server>,
        port: u16,
        dir: TempDir,
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            self.server.stop();
        }
    }

    /// A kanshi of its own, listening on this machine only.
    fn bench(adjust: impl FnOnce(&mut Config)) -> Bench {
        let dir = TempDir::new();
        dir.file("disk/folder/file", 100_000);
        let file = dir.path().join("kanshi.env");
        let mut cfg = Config::load(Flags { file: Some(file.to_string_lossy().into()), ..Flags::default() });
        cfg.port = free_port();
        cfg.storage_roots = vec![format!("Disk={}", dir.path().join("disk").display())];
        cfg.storage_cache = None;
        cfg.host_root.clear();
        cfg.history_dir = Some(dir.path().join("history"));
        // Not a closed port: Windows takes two seconds to find one refused.
        cfg.docker_host = if cfg!(windows) { "npipe:////./pipe/kanshi-none" } else { "tcp://127.0.0.1:1" }.into();
        cfg.settings.access = "local".into();
        cfg.settings.poll = Duration::from_secs(1);
        adjust(&mut cfg);
        let port = cfg.port;
        let (listeners, handle) = Listeners::open(port, Mode::default()).unwrap();
        let server = Server::new(cfg, "test", handle);
        let me = server.clone();
        thread::spawn(move || {
            listeners.run(|conn, peer| {
                let me = me.clone();
                crate::http::spawn(conn, peer.ip(), move |req| me.handle(req));
            });
        });
        Bench { server, port, dir }
    }

    impl Bench {
        fn send(&self, req: Request) -> (u16, String) {
            match self.server.handle(&req) {
                Reply::Response(r) => (r.status, String::from_utf8_lossy(&r.body).into_owned()),
                Reply::Take(_) => panic!("a stream"),
            }
        }

        fn get(&self, url: &str) -> Value {
            let (status, body) = self.send(Request::new("GET", url, &[("Host", "localhost")], ""));
            assert_eq!(status, 200, "{url}: {body}");
            serde_json::from_str(&body).unwrap()
        }

        fn post(&self, url: &str, body: &str) -> (u16, String) {
            self.send(Request::new("POST", url, &[("Host", "localhost"), ("X-Kanshi", "1")], body))
        }

        fn saved(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("dashboard.env")).unwrap_or_default()
        }
    }

    #[test]
    fn the_page_and_its_readings_are_served() {
        let b = bench(|_| {});
        let (status, page) = b.send(Request::new("GET", "/", &[("Host", "127.0.0.1:8100")], ""));
        assert!(status == 200 && page.contains("<title>"));
        assert_eq!(b.get("/healthz")["ok"], true);
        assert!(b.get("/api/vitals")["memory"]["total"].as_u64().unwrap() > 0);
        assert_eq!(b.get("/api/containers")["unavailable"], true);
        assert_eq!(b.get("/api/config")["version"], "test");
        assert_eq!(b.get("/api/storage")["roots"][0]["name"], "Disk");
        eventually("the folder to be sized", || {
            let l = b.get("/api/storage/dir?root=0&path=");
            l["pending"] == 0 && l["dirs"][0]["size"].as_u64().unwrap() >= 100_000
        });
        assert_eq!(b.post("/api/storage/rescan?root=0&path=", "").0, 200);
        for (method, url, want) in [
            ("GET", "/api/storage/dir?root=7", 404),
            ("GET", "/api/storage/dir?root=x", 400),
            ("GET", "/static/none.js", 404),
            ("GET", "/none", 404),
            ("DELETE", "/", 405),
            ("POST", "/api/none", 404),
        ] {
            assert_eq!(b.send(Request::new(method, url, &[("Host", "[::1]"), ("X-Kanshi", "1")], "")).0, want, "{url}");
        }
    }

    #[test]
    fn a_stream_shows_the_first_reading_and_the_ones_after() {
        let b = bench(|_| {});
        let mut conn = TcpStream::connect(("127.0.0.1", b.port)).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(conn, "GET /api/stream HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut seen = String::new();
        while seen.matches("data: {\"vitals\":{").count() < 3 {
            let mut buf = [0; 4096];
            let n = conn.read(&mut buf).unwrap();
            assert!(n > 0, "it ended after {seen}");
            seen.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        assert!(seen.contains("\"storage\":{\"scanning\":false"));
    }

    #[test]
    fn only_names_of_this_machine_are_answered_to() {
        let b = bench(|c| c.allowed_hosts = vec!["dash.example.com".into()]);
        let me = b.server.hostname.clone();
        for good in [
            "localhost",
            "localhost:8100",
            "LocalHost.",
            "127.0.0.1:80",
            "[::1]:8100",
            "192.168.1.9",
            "fd7a:115c:a1e0::1",
            "box.tail1234.ts.net",
            &me,
            &format!("{me}.local:8100"),
            &format!("{me}.home.arpa"),
            "dash.example.com:443",
        ] {
            assert!(b.server.host(good).is_some(), "{good}");
        }
        for bad in
            ["", "evil.com", "localhost.evil.com", "127.0.0.1.evil.com", "ts.net.evil.com", &format!("{me}.evil.com")]
        {
            assert_eq!(b.send(Request::new("GET", "/api/vitals", &[("Host", bad)], "")).0, 403, "{bad}");
        }
    }

    #[test]
    fn settings_change_from_nearby_and_nowhere_else() {
        let b = bench(|c| c.allowed_hosts = vec!["dash.example.com".into()]);
        let ask = |peer: &str, headers: &[(&str, &str)]| {
            let mut req = Request::new("POST", "/api/settings", headers, "{\"storage_cpu\":33}");
            req.peer = Some(peer.parse().unwrap());
            b.send(req).0
        };
        let direct = [("Host", "192.168.1.9:8100"), ("X-Kanshi", "1")];
        for near in ["127.0.0.1", "192.168.1.40", "::ffff:10.0.0.3", "100.101.102.103", "fd7a:115c:a1e0::5", "fe80::1"]
        {
            assert_eq!(ask(near, &direct), 200, "{near}");
        }
        for far in ["8.8.8.8", "2606:4700::1", "172.200.0.1"] {
            assert_eq!(ask(far, &direct), 403, "{far}");
        }
        // Another site's page, and a proxy that anybody may be behind.
        assert_eq!(ask("192.168.1.40", &direct[..1]), 403);
        let with = |extra| [direct[0], direct[1], extra];
        assert_eq!(ask("192.168.1.40", &with(("Origin", "http://192.168.1.9:8100"))), 200);
        assert_eq!(ask("192.168.1.40", &with(("Origin", "http://evil.com"))), 403);
        assert_eq!(ask("192.168.1.40", &with(("Origin", "null"))), 403);
        for proxied in PROXY_HEADERS {
            assert_eq!(ask("127.0.0.1", &with((proxied, "1.2.3.4"))), 403, "{proxied}");
        }
        assert_eq!(ask("127.0.0.1", &[("Host", "dash.example.com"), direct[1]]), 403);

        // nginx, the way it comes: it says nothing of whom it asks for, other
        // than by the version it speaks.
        let mut conn = TcpStream::connect(("127.0.0.1", b.port)).unwrap();
        let post = "POST /api/settings HTTP/1.0\r\nHost: 127.0.0.1:8100\r\nConnection: close\r\nX-Kanshi: 1\r\n\
                    Content-Length: 18\r\n\r\n{\"storage_cpu\":34}";
        conn.write_all(post.as_bytes()).unwrap();
        let mut answer = String::new();
        conn.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 403 ") && answer.contains("proxy"), "{answer}");
    }

    #[test]
    fn who_may_change_settings_can_be_set() {
        let try_from = |editors, peer: &str, host: &str| {
            let b = bench(|c| {
                c.editors = editors;
                c.allowed_hosts = vec!["dash.example.com".into()];
            });
            let mut req = Request::new("GET", "/api/settings", &[("Host", host)], "");
            req.peer = Some(peer.parse::<IpAddr>().unwrap());
            let (_, body) = b.send(req);
            let state: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(state["editable"] == false, state["reason"].is_string());
            state["editable"] == true && state["access"]["editable"] == true
        };
        assert!(try_from(Editors::Local, "::1", "localhost"));
        assert!(!try_from(Editors::Local, "192.168.1.4", "192.168.1.9"));
        assert!(!try_from(Editors::Off, "127.0.0.1", "localhost"));
        assert!(try_from(Editors::All, "8.8.8.8", "dash.example.com"));
    }

    #[test]
    fn a_change_is_applied_and_saved() {
        let b = bench(|_| {});
        let before = b.get("/api/settings");
        assert_eq!((&before["history_days"], &before["saves"]), (&30.0.into(), &true.into()));
        assert_eq!(before["access"]["mode"], "local");
        let body = r#"{"history_days":90,"storage_refresh":true,"storage_cpu":25,"poll_interval":2,
                       "storage_exclude":["/srv/a b", " ", "/x#1"]}"#;
        let body =
            if cfg!(windows) { body.replace("/srv/a b", "C:/srv/a b").replace("/x#1", "C:/x#1") } else { body.into() };
        let (status, after) = b.post("/api/settings", &body);
        assert_eq!(status, 200, "{after}");
        let after: Value = serde_json::from_str(&after).unwrap();
        assert_eq!(after, b.get("/api/settings"));
        assert_eq!((&after["storage_cpu"], &after["poll_interval"]), (&25.0.into(), &2.0.into()));
        assert_eq!(after["storage_exclude"].as_array().unwrap().len(), 2);
        assert_eq!(b.get("/api/history")["retention"], 90.0 * 86_400.0);

        // As the next start reads it.
        let file = b.dir.path().join("kanshi.env").to_string_lossy().into_owned();
        let s = Config::load(Flags { file: Some(file), ..Flags::default() }).settings;
        assert_eq!((s.history_days, s.storage_cpu, s.poll.as_secs(), s.storage_refresh), (90.0, 25.0, 2, true));
        assert_eq!(s.storage_exclude.len(), 2);

        let saved = b.saved();
        for bad in [
            r#"{"history_days":-1}"#,
            r#"{"history_days":1e9}"#,
            r#"{"storage_cpu":0}"#,
            r#"{"poll_interval":0.1}"#,
            r#"{"storage_exclude":["relative"]}"#,
            r#"{"storage_exclude":["/a,/b"]}"#,
            r#"{"access":"nonsense"}"#,
            "{",
        ] {
            assert_eq!(b.post("/api/settings", bad).0, 400, "{bad}");
        }
        assert_eq!((b.saved(), b.get("/api/settings")), (saved, after));
    }

    #[test]
    fn a_change_that_fails_changes_nothing() {
        let b = bench(|c| c.history_dir = c.history_dir.as_ref().map(|d| d.with_file_name("disk/folder/file")));
        let before = b.get("/api/settings");
        assert!(before["history_error"].is_string());
        let (status, why) = b.post("/api/settings", r#"{"access":"tailscale","history_days":7,"storage_cpu":50}"#);
        assert!(status == 500 && why.contains("history"), "{why}");
        assert_eq!(b.get("/api/settings"), before);
        assert!(b.saved().is_empty());
    }

    #[test]
    fn nobody_locks_themselves_out_by_accident() {
        let b = bench(|_| {});
        let ask = |body: &str| {
            let headers = [("Host", "192.168.1.9:8100"), ("X-Kanshi", "1")];
            let mut req = Request::new("POST", "/api/settings", &headers, body);
            (req.peer, req.local) = (Some("192.168.1.40".parse().unwrap()), Some("192.168.1.9".parse().unwrap()));
            b.send(req)
        };
        let (status, why) = ask(r#"{"access":"tailscale"}"#);
        assert!(status == 409 && why.contains("confirm") && why.contains("192.168.1.9:8100"), "{why}");
        assert!(b.saved().is_empty());
        assert_eq!(ask(r#"{"access":"tailscale","force":true}"#).0, 200);
        assert!(b.saved().contains("KANSHI_ACCESS=\"tailscale\""));
        assert_eq!(b.get("/api/access")["source"], "dashboard");

        let b = bench(|c| c.settings.access_source = Source::Flag);
        assert_eq!(b.post("/api/access", r#"{"mode":"lan"}"#).0, 409);
        assert_eq!(b.get("/api/settings")["access"]["editable"], false);
        assert_eq!(b.get("/api/settings")["editable"], true);
    }

    #[test]
    fn history_is_kept_and_can_be_turned_off_and_on() {
        let b = bench(|c| c.history_interval = Duration::from_millis(300));
        assert_eq!(b.get("/api/history")["enabled"], true);
        let points = |b: &Bench| b.get("/api/history")["points"].as_array().unwrap().len();
        eventually("two records with nobody watching", || points(&b) >= 2);
        let last = b.get("/api/history")["last"].as_i64().unwrap();
        let at = b.get(&format!("/api/history/at?t={last}"));
        assert!(at["t"] == last && at["frame"]["vitals"]["cpu"].is_object() && at["frame"]["docker"].is_object());
        assert_eq!(b.send(Request::new("GET", "/api/history/at?t=5&dir=-1", &[("Host", "localhost")], "")).0, 404);

        assert_eq!(b.post("/api/history", r#"{"days":0}"#).0, 200);
        assert_eq!(b.get("/api/history")["enabled"], false);
        assert_eq!(b.send(Request::new("GET", "/api/history/at?t=5", &[("Host", "localhost")], "")).0, 404);
        assert_eq!(b.post("/api/history", r#"{"days":7}"#).0, 200);
        assert!(points(&b) >= 2, "what was there is there again");

        // There can be no folder inside a file.
        let b = bench(|c| c.history_dir = Some(std::env::current_exe().unwrap().join("history")));
        assert!(b.get("/api/settings")["history_error"].is_string());
        assert_eq!(b.post("/api/history", r#"{"days":7}"#).0, 500);
    }
}
