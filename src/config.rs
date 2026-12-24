//! Runtime configuration.
//!
//! Every setting is an environment variable. The same KEY=VALUE pairs can also
//! live in an optional kanshi.env file, which is what makes a double-clicked
//! Windows executable configurable at all. What is changed from the dashboard
//! goes to a file of its own, dashboard.env, next to it.
//!
//! Precedence is flag, then dashboard, then environment, then kanshi.env, then
//! the built-in default. The dashboard beats the environment on purpose: the
//! Compose file sets every variable, so the other way round nothing could ever
//! be changed from the page.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{env, fs, io};

use serde::Serialize;

pub const FILE_NAME: &str = "kanshi.env";
const DASHBOARD_FILE: &str = "dashboard.env";

/// Where a setting's value came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Default,
    File,
    Env,
    Dashboard,
    Flag,
}

/// Who may change settings from the dashboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Editors {
    /// This computer, and devices on a private network or the tailnet.
    Network,
    /// Only this computer.
    Local,
    /// Anyone who can open the dashboard, through a proxy included.
    All,
    /// Nobody.
    Off,
}

/// The settings the dashboard can change while kanshi runs.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub access: String,
    pub access_source: Source,
    /// Days of history to keep. Zero is off.
    pub history_days: f64,
    /// How often the live view is sampled.
    pub poll: Duration,
    /// Host paths the storage map skips entirely.
    pub storage_exclude: Vec<String>,
    /// Share of one core, in percent, a walk somebody waits for may average.
    pub storage_cpu: f64,
    /// Keep the folders opened lately measured while nobody is watching.
    pub storage_refresh: bool,
}

/// Everything else, read once at startup.
#[derive(Clone, Debug)]
pub struct Config {
    pub settings: Settings,
    pub editors: Editors,
    /// Everything stops once no browser has been connected for this long,
    /// history aside.
    pub idle_timeout: Duration,
    pub docker_host: String,
    pub docker_concurrency: usize,
    /// "auto", "label=path" or "path".
    pub storage_roots: Vec<String>,
    /// A cached folder size older than this is measured again when seen.
    pub storage_interval: Duration,
    /// Rescan leaves folders measured more recently than this alone.
    pub storage_min_rescan: Duration,
    /// Levels below a walked folder that are remembered from the same walk.
    pub tree_depth: usize,
    /// None keeps folder sizes in memory only.
    pub storage_cache: Option<PathBuf>,
    pub history_interval: Duration,
    pub history_dir: Option<PathBuf>,
    /// Where the host's / is mounted when running in a container, or "".
    pub host_root: String,
    pub port: u16,
    pub allowed_hosts: Vec<String>,
    /// Where dashboard changes are saved. None when there is nowhere sensible.
    pub dashboard_file: Option<PathBuf>,
    /// Serve the frontend from this folder instead of the executable.
    pub web_dir: Option<PathBuf>,
    /// The settings that had to be ignored, for the caller to log.
    pub warnings: Vec<String>,
}

/// Command-line overrides.
#[derive(Default, Debug, PartialEq)]
pub struct Flags {
    pub access: Option<String>,
    pub port: Option<u16>,
    pub file: Option<String>,
}

const DAY: f64 = 86_400.0;
pub const MAX_HISTORY_DAYS: f64 = 3660.0;
pub const POLL_RANGE: (f64, f64) = (1.0, 3600.0);

impl Config {
    /// Unparseable or out-of-range values fall back to the default rather than
    /// refusing to start: a typo in one knob should not take the dashboard
    /// down.
    pub fn load(flags: Flags) -> Config {
        let env = |name: &str| env::var(name).ok();
        let file = find_file(flags.file.as_deref(), &env);
        Self::from(flags, file, &env)
    }

    fn from(flags: Flags, file: Option<PathBuf>, env: &dyn Fn(&str) -> Option<String>) -> Config {
        let dashboard_file = file.as_ref().map(|f| f.with_file_name(DASHBOARD_FILE));
        let read = |p: &Option<PathBuf>| p.as_ref().and_then(|p| read_file(p).ok()).unwrap_or_default();
        let mut l = Lookup { dashboard: read(&dashboard_file), env, file: read(&file), warnings: Vec::new() };

        let (access, access_source) = l.access(flags.access);
        let settings = Settings {
            access,
            access_source,
            history_days: l.number("KANSHI_HISTORY_DAYS", 30.0, 0.0, MAX_HISTORY_DAYS),
            poll: l.seconds("KANSHI_POLL_INTERVAL", 5.0, POLL_RANGE.0, POLL_RANGE.1),
            storage_exclude: l.list("KANSHI_STORAGE_EXCLUDE", ""),
            storage_cpu: l.number("KANSHI_STORAGE_CPU", 10.0, 1.0, 100.0),
            storage_refresh: l.choice("KANSHI_STORAGE_REFRESH", false, "on or off", on_off),
        };
        Config {
            settings,
            editors: l.choice("KANSHI_SETTINGS", Editors::Network, "on, local, all or off", |v| match v {
                "local" | "localhost" => Some(Editors::Local),
                "all" => Some(Editors::All),
                _ => on_off(v).map(|on| if on { Editors::Network } else { Editors::Off }),
            }),
            idle_timeout: l.seconds("KANSHI_IDLE_TIMEOUT", 30.0, 5.0, DAY),
            docker_host: l.docker_host(),
            docker_concurrency: l.number("KANSHI_DOCKER_CONCURRENCY", 8.0, 1.0, 64.0) as usize,
            storage_roots: l.list("KANSHI_STORAGE_ROOTS", "auto"),
            storage_interval: l.seconds("KANSHI_STORAGE_INTERVAL", 6.0 * 3600.0, 60.0, 366.0 * DAY),
            storage_min_rescan: l.seconds("KANSHI_STORAGE_MIN_RESCAN", 30.0, 1.0, 366.0 * DAY),
            tree_depth: l.number("KANSHI_TREE_DEPTH", 4.0, 1.0, 32.0) as usize,
            storage_cache: l.path("KANSHI_STORAGE_CACHE", "storage.cache"),
            history_interval: l.seconds("KANSHI_HISTORY_INTERVAL", 30.0, 5.0, DAY),
            history_dir: l.path("KANSHI_HISTORY_DIR", "history"),
            host_root: l.get("KANSHI_HOST_ROOT").unwrap_or_default().trim_end_matches(['/', '\\']).to_string(),
            port: flags.port.unwrap_or_else(|| l.number("KANSHI_PORT", 8100.0, 1.0, 65535.0) as u16),
            allowed_hosts: l.list("KANSHI_ALLOWED_HOSTS", ""),
            web_dir: l.get("KANSHI_WEB_DIR").map(PathBuf::from),
            dashboard_file,
            warnings: l.warnings,
        }
    }
}

fn on_off(v: &str) -> Option<bool> {
    match v {
        "on" | "true" | "yes" | "1" => Some(true),
        "off" | "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

struct Lookup<'a> {
    dashboard: HashMap<String, String>,
    env: &'a dyn Fn(&str) -> Option<String>,
    file: HashMap<String, String>,
    warnings: Vec<String>,
}

impl Lookup<'_> {
    fn sources(&self, name: &str) -> [(Option<String>, Source); 3] {
        let tidy = |v: Option<String>| v.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        [
            // A choice made on the page counts even when it is "nothing",
            // such as an emptied list of folders to skip.
            (self.dashboard.get(name).cloned(), Source::Dashboard),
            (tidy((self.env)(name)), Source::Env),
            (tidy(self.file.get(name).cloned()), Source::File),
        ]
    }

    fn get(&self, name: &str) -> Option<String> {
        self.sources(name).into_iter().find_map(|(v, _)| v).filter(|v| !v.is_empty())
    }

    /// KANSHI_HOST is the setting KANSHI_ACCESS replaced. It is still honoured,
    /// one level below KANSHI_ACCESS from the same source, so an old .env keeps
    /// meaning what it meant.
    fn access(&self, flag: Option<String>) -> (String, Source) {
        if let Some(v) = flag.filter(|v| !v.is_empty()) {
            return (v, Source::Flag);
        }
        for ((access, src), (host, _)) in self.sources("KANSHI_ACCESS").into_iter().zip(self.sources("KANSHI_HOST")) {
            if let Some(v) = access.filter(|v| !v.is_empty()) {
                return (v, src);
            }
            if let Some(v) = host.filter(|v| !v.is_empty()) {
                return (v, src);
            }
        }
        ("local".into(), Source::Default)
    }

    /// DOCKER_HOST like the docker CLI, then the older bare socket path, then
    /// the platform default.
    fn docker_host(&self) -> String {
        if let Some(v) = self.get("DOCKER_HOST") {
            return v;
        }
        match self.get("KANSHI_DOCKER_SOCKET") {
            Some(v) if v.contains("://") => v,
            Some(v) => format!("unix://{v}"),
            None if cfg!(windows) => "npipe:////./pipe/docker_engine".into(),
            None => "unix:///var/run/docker.sock".into(),
        }
    }

    /// The range is checked rather than just the sign: a parsed NaN or 1e30
    /// would otherwise become an interval nothing ever wakes from.
    fn number(&mut self, name: &str, def: f64, lo: f64, hi: f64) -> f64 {
        let Some(v) = self.get(name) else { return def };
        match v.parse::<f64>() {
            Ok(n) if n >= lo && n <= hi => n,
            _ => {
                self.ignore(name, &v, &format!("a number from {lo} to {hi}"), &def.to_string());
                def
            }
        }
    }

    fn seconds(&mut self, name: &str, def: f64, lo: f64, hi: f64) -> Duration {
        Duration::from_secs_f64(self.number(name, def, lo, hi))
    }

    fn choice<T: Copy>(&mut self, name: &str, def: T, want: &str, parse: impl Fn(&str) -> Option<T>) -> T {
        let Some(v) = self.get(name) else { return def };
        parse(&v.to_lowercase()).unwrap_or_else(|| {
            self.ignore(name, &v, want, "the default");
            def
        })
    }

    fn list(&self, name: &str, def: &str) -> Vec<String> {
        let raw = self.sources(name).into_iter().find_map(|(v, _)| v).unwrap_or_else(|| def.into());
        split_list(&raw)
    }

    fn path(&self, name: &str, file: &str) -> Option<PathBuf> {
        self.get(name).map(PathBuf::from).or_else(|| Some(cache_dir()?.join("kanshi").join(file)))
    }

    fn ignore(&mut self, name: &str, value: &str, want: &str, def: &str) {
        self.warnings.push(format!("ignoring {name}={value:?}, which is not {want}; using {def}"));
    }
}

pub fn split_list(raw: &str) -> Vec<String> {
    raw.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

/* ── where files live ───────────────────────────────────────────────────── */

fn dir_from(var: &str, home_sub: &str) -> Option<PathBuf> {
    let set = |v: &str| env::var_os(v).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) { set(var) } else { set(var).or_else(|| Some(set("HOME")?.join(home_sub))) }
}

fn cache_dir() -> Option<PathBuf> {
    dir_from(if cfg!(windows) { "LocalAppData" } else { "XDG_CACHE_HOME" }, ".cache")
}

fn config_dir() -> Option<PathBuf> {
    dir_from(if cfg!(windows) { "APPDATA" } else { "XDG_CONFIG_HOME" }, ".config")
}

/// The settings file: an explicit path, else kanshi.env next to the
/// executable, else one in the user's config folder. It may not exist yet:
/// this is also where the dashboard's own file goes.
fn find_file(explicit: Option<&str>, env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let named = explicit.map(String::from).or_else(|| env("KANSHI_CONFIG")).map(|p| p.trim().to_string());
    if let Some(p) = named.filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    if let Ok(exe) = env::current_exe() {
        let p = exe.with_file_name(FILE_NAME);
        if p.is_file() {
            return Some(p);
        }
    }
    Some(config_dir()?.join("kanshi").join(FILE_NAME))
}

/* ── KEY=VALUE files ────────────────────────────────────────────────────── */

/// Parses a KEY=VALUE file: blank lines and # comments are skipped, "export "
/// is tolerated, and a value may be quoted. A later line wins.
fn read_file(path: &Path) -> io::Result<HashMap<String, String>> {
    let raw = String::from_utf8_lossy(&fs::read(path)?).into_owned();
    Ok(raw.lines().filter_map(parse_line).map(|(k, v)| (k.to_string(), v.to_string())).collect())
}

fn parse_line(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.starts_with('#') {
        return None;
    }
    let (key, value) = line.strip_prefix("export ").unwrap_or(line).split_once('=')?;
    let (key, mut value) = (key.trim(), value.trim());
    let quoted = value.len() >= 2
        && matches!(value.as_bytes()[0], b'"' | b'\'')
        && value.as_bytes()[0] == value.as_bytes()[value.len() - 1];
    if quoted {
        value = &value[1..value.len() - 1];
    } else if let Some(i) = value.find(" #") {
        value = value[..i].trim_end();
    }
    (!key.is_empty()).then_some((key, value))
}

/// Sets keys in the file, keeping every other line, comments included, as it
/// was. The write goes through a rename, so a crash cannot leave half a file.
pub fn save(path: &Path, changes: &[(&str, String)]) -> io::Result<()> {
    let old = match fs::read(path) {
        Ok(raw) => String::from_utf8_lossy(&raw).into_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            "# Written by the dashboard's Settings. These win over the environment;\n# delete a line, or the file, to go back.\n".into()
        }
        Err(e) => return Err(e),
    };
    let mut lines: Vec<String> = Vec::new();
    for line in old.lines() {
        match parse_line(line) {
            Some((k, _)) if changes.iter().any(|(c, _)| *c == k) => {}
            _ => lines.push(line.to_string()),
        }
    }
    // Quoted, so a folder name with " #" in it reads back whole.
    lines.extend(changes.iter().map(|(k, v)| format!("{k}=\"{}\"", v.replace(['\r', '\n'], " "))));
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    replace_file(path, (lines.join("\n") + "\n").as_bytes())
}

/// Writes a file whole or not at all.
pub fn replace_file(path: &Path, body: &[u8]) -> io::Result<()> {
    let tmp = temp_name(path);
    fs::write(&tmp, body).and_then(|()| fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

pub fn temp_name(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    path.with_file_name(name)
}

/// Whether the dashboard's file could be written. In a container with a
/// read-only filesystem it cannot, and the page says so.
pub fn writable(path: &Path) -> bool {
    let Some(dir) = path.parent() else { return false };
    let probe = dir.join(".kanshi-probe.tmp");
    fs::create_dir_all(dir).is_ok() && fs::write(&probe, b"").is_ok() && fs::remove_file(&probe).is_ok()
}

/// Deletes temporary files a crash left next to `path`, earlier versions'
/// included. Only ones over a minute old go, so a save under way in another
/// kanshi sharing the folder is left alone.
pub fn remove_leftovers(path: &Path) {
    let Some(entries) = path.parent().and_then(|d| fs::read_dir(d).ok()) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let ours = (name.starts_with(".kanshi-") && (name.ends_with(".tmp") || name.ends_with(".env")))
            || name == format!("{DASHBOARD_FILE}.tmp");
        let old = e.metadata().is_ok_and(|m| {
            m.is_file()
                && m.modified().is_ok_and(|t| SystemTime::now().duration_since(t).is_ok_and(|d| d.as_secs() > 60))
        });
        if ours && old {
            let _ = fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn load(flags: Flags, dir: &TempDir, env: &[(&str, &str)]) -> Config {
        let env: HashMap<String, String> = env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Config::from(flags, Some(dir.path().join(FILE_NAME)), &|n| env.get(n).cloned())
    }

    #[test]
    fn lines_parse_like_a_compose_env_file() {
        for (line, want) in [
            ("A=1", Some(("A", "1"))),
            ("  export A = b c  ", Some(("A", "b c"))),
            ("A=\"x # y\"", Some(("A", "x # y"))),
            ("A=x # note", Some(("A", "x"))),
            ("A='", Some(("A", "'"))),
            ("A=", Some(("A", ""))),
            ("# A=1", None),
            ("", None),
            ("=1", None),
            ("nothing", None),
        ] {
            assert_eq!(parse_line(line), want, "{line:?}");
        }
    }

    #[test]
    fn precedence_is_flag_dashboard_environment_file_default() {
        let dir = TempDir::new();
        let c = load(Flags::default(), &dir, &[]);
        assert_eq!((c.settings.access.as_str(), c.settings.access_source), ("local", Source::Default));

        fs::write(dir.path().join(FILE_NAME), "KANSHI_ACCESS=lan\nKANSHI_PORT=9000\nKANSHI_HISTORY_DAYS=3\n").unwrap();
        let c = load(Flags::default(), &dir, &[]);
        assert_eq!((c.settings.access.as_str(), c.settings.access_source, c.port), ("lan", Source::File, 9000));
        assert_eq!(c.settings.history_days, 3.0);

        let env = [("KANSHI_ACCESS", "tailscale"), ("KANSHI_HISTORY_DAYS", ""), ("KANSHI_STORAGE_EXCLUDE", "/a,/b")];
        let c = load(Flags::default(), &dir, &env);
        assert_eq!((c.settings.access.as_str(), c.settings.access_source), ("tailscale", Source::Env));
        assert_eq!(c.settings.history_days, 3.0, "an empty variable is not a value");

        let changes = [("KANSHI_ACCESS", "all".to_string()), ("KANSHI_STORAGE_EXCLUDE", String::new())];
        save(c.dashboard_file.as_ref().unwrap(), &changes).unwrap();
        let c = load(Flags::default(), &dir, &env);
        assert_eq!((c.settings.access.as_str(), c.settings.access_source), ("all", Source::Dashboard));
        assert!(c.settings.storage_exclude.is_empty(), "emptied on the page, so the variable no longer counts");

        let c = load(Flags { access: Some("local".into()), port: Some(1234), file: None }, &dir, &env);
        assert_eq!((c.settings.access.as_str(), c.settings.access_source, c.port), ("local", Source::Flag, 1234));
    }

    #[test]
    fn the_old_host_setting_still_counts_below_access_from_the_same_source() {
        let dir = TempDir::new();
        fs::write(dir.path().join(FILE_NAME), "KANSHI_ACCESS=lan\n").unwrap();
        assert_eq!(load(Flags::default(), &dir, &[("KANSHI_HOST", "0.0.0.0")]).settings.access, "0.0.0.0");
    }

    #[test]
    fn history_is_on_unless_turned_off() {
        let dir = TempDir::new();
        assert_eq!(load(Flags::default(), &dir, &[]).settings.history_days, 30.0);
        assert_eq!(load(Flags::default(), &dir, &[("KANSHI_HISTORY_DAYS", "0")]).settings.history_days, 0.0);
    }

    #[test]
    fn numbers_out_of_range_fall_back_and_say_so() {
        let dir = TempDir::new();
        for bad in ["NaN", "inf", "-1", "1e30", "0", "soon"] {
            let c = load(Flags::default(), &dir, &[("KANSHI_POLL_INTERVAL", bad)]);
            assert_eq!(c.settings.poll, Duration::from_secs(5), "{bad}");
            assert_eq!(c.warnings.len(), 1, "{bad}");
        }
        let c = load(Flags::default(), &dir, &[("KANSHI_STORAGE_REFRESH", "maybe"), ("KANSHI_SETTINGS", "local")]);
        assert!(!c.settings.storage_refresh && c.editors == Editors::Local && c.warnings.len() == 1);
    }

    #[test]
    fn saving_keeps_the_rest_of_the_file() {
        let dir = TempDir::new();
        let path = dir.path().join("sub").join("dashboard.env");
        save(&path, &[("A", "1".into())]).unwrap();
        fs::write(&path, "# mine\nA=1\nB=2\nA=3\n").unwrap();
        save(&path, &[("A", "/x #y".into())]).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "# mine\nB=2\nA=\"/x #y\"\n");
        assert_eq!(read_file(&path).unwrap()["A"], "/x #y");
        assert!(writable(&path));
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "no temporary files left");
    }
}
