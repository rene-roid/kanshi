//! kanshi: a one-page glance at a machine.

mod access;
mod assets;
mod config;
mod docker;
mod history;
mod http;
mod listen;
mod live;
mod roots;
mod server;
mod storage;
mod stream;
mod sys;
#[cfg(test)]
mod testing;
mod vitals;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::ExitCode;
use std::time::Duration;
use std::{env, io, thread};

use access::Mode;
use config::{Config, Flags, Source};
use listen::Listeners;

/// Set by the release build.
const VERSION: &str = match option_env!("KANSHI_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => "dev",
};

const HELP: &str = "\
kanshi: a one-page glance at your machine

Usage: kanshi [flags]

  --access MODE   who can open the dashboard: local, lan, tailscale, all, or
                  specific addresses, combined with commas
  --port N        port to listen on (default 8100)
  --config FILE   settings file (default: kanshi.env next to the executable,
                  else in your config folder)
  --open          open the dashboard in the default browser (--open=false not to)
  --healthcheck   check a kanshi running on this machine and exit
  --version       print the version and exit
  --help          print this and exit

Settings can also be environment variables, and most can be changed from the
dashboard; see https://github.com/rene-roid/kanshi";

#[derive(Default)]
struct Args {
    flags: Flags,
    open: Option<bool>,
    healthcheck: bool,
}

/// Reads the command line. One dash or two, and a value after a space or "=".
fn parse(args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut out = Args::default();
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        let bare = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')).unwrap_or("");
        let (name, value) = match bare.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (bare, None),
        };
        let mut wanted = || value.clone().or_else(|| args.next()).ok_or(format!("{arg} needs a value"));
        match name {
            "access" => out.flags.access = Some(wanted()?),
            "config" => out.flags.file = Some(wanted()?),
            "port" => {
                let v = wanted()?;
                out.flags.port = Some(v.parse().ok().filter(|p| *p > 0).ok_or(format!("{v:?} is not a port"))?);
            }
            "open" => out.open = Some(!matches!(value.as_deref(), Some("false" | "0"))),
            "healthcheck" => out.healthcheck = true,
            "version" | "v" => return Err(format!("kanshi {VERSION}")),
            "help" | "h" => return Err(HELP.into()),
            _ => return Err(format!("unknown argument {arg}; see kanshi --help")),
        }
    }
    Ok(out)
}

fn main() -> ExitCode {
    let args = match parse(env::args().skip(1)) {
        Ok(args) => args,
        Err(text) => {
            let asked = text.starts_with("kanshi");
            if asked {
                println!("{text}")
            } else {
                eprintln!("{text}")
            }
            return if asked { ExitCode::SUCCESS } else { ExitCode::from(2) };
        }
    };
    let cfg = Config::load(args.flags);
    if args.healthcheck {
        return match healthcheck(cfg.port) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }
    let own_console = sys::own_console();
    match run(cfg, args.open.unwrap_or(own_console)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log!("{e}");
            if own_console {
                // The window would be gone before anyone could read that.
                eprintln!("\nPress Enter to close.");
                let _ = io::stdin().read(&mut [0]);
            }
            ExitCode::FAILURE
        }
    }
}

fn run(mut cfg: Config, open: bool) -> Result<(), String> {
    sys::tune();
    let mode = Mode::parse(&cfg.settings.access).unwrap_or_else(|e| {
        cfg.warnings.push(format!("{e}; only listening on this computer"));
        cfg.settings.access_source = Source::Default;
        Mode::default()
    });
    let (listeners, handle) = Listeners::open(cfg.port, mode.clone())?;
    handle.stop_on_signal();
    banner(&cfg, &mode, &handle);
    let port = cfg.port;
    let server = server::Server::new(cfg, VERSION, handle);
    if open {
        thread::spawn(move || sys::open_browser(&format!("http://localhost:{port}/")));
    }
    listeners.run(|conn, peer| {
        let server = server.clone();
        http::spawn(conn, peer.ip(), move |req| server.handle(req));
    });
    server.stop();
    Ok(())
}

fn banner(cfg: &Config, mode: &Mode, handle: &listen::Handle) {
    let from = match cfg.settings.access_source {
        Source::Default => "",
        Source::Flag => " (from --access)",
        Source::Env => " (from the environment)",
        Source::File => " (from kanshi.env)",
        Source::Dashboard => " (set from the dashboard)",
    };
    let mut out = format!("kanshi {VERSION} — access: {mode}{from}\n");
    for l in handle.links() {
        out += &format!("  {:<10} {}\n", format!("{}:", l.kind), l.url);
    }
    let _ = io::stdout().write_all(out.as_bytes());
    if mode.all {
        log!("warning: access \"all\" listens on every interface, and kanshi has no login");
    }
}

/// Asks the kanshi on this machine whether it is well, for Docker, which has
/// nothing else to run in an image with a single file in it.
fn healthcheck(port: u16) -> Result<(), String> {
    let time = Duration::from_secs(4);
    let ask = || -> io::Result<String> {
        let mut conn = TcpStream::connect_timeout(&(access::LOOP4, port).into(), time)?;
        conn.set_read_timeout(Some(time))?;
        conn.set_write_timeout(Some(time))?;
        conn.write_all(
            format!("GET /healthz HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n").as_bytes(),
        )?;
        let mut answer = String::new();
        conn.read_to_string(&mut answer)?;
        Ok(answer.lines().next().unwrap_or("").to_string())
    };
    match ask() {
        Ok(status) if status.contains(" 200 ") => Ok(()),
        Ok(status) => Err(format!("unhealthy: {status}")),
        Err(e) => Err(format!("unhealthy: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Result<Args, String> {
        parse(line.split_whitespace().map(String::from))
    }

    #[test]
    fn the_command_line_is_read() {
        let a = args("--access lan,tailscale -port=9000 --config /x/kanshi.env --open=false").unwrap();
        let flags =
            Flags { access: Some("lan,tailscale".into()), port: Some(9000), file: Some("/x/kanshi.env".into()) };
        assert_eq!((a.flags, a.open, a.healthcheck), (flags, Some(false), false));
        assert_eq!(args("-open -healthcheck").map(|a| (a.open, a.healthcheck)), Ok((Some(true), true)));
        assert!(args("").unwrap().open.is_none());
        for bad in ["--port 0", "--port x", "--access", "--nonsense", "stray"] {
            assert!(args(bad).is_err_and(|e| !e.starts_with("kanshi")), "{bad}");
        }
        assert!(args("--version").is_err_and(|v| v.starts_with("kanshi ")));
    }
}
