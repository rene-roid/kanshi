use super::*;

const MACHINE: Machine = Machine { cores: 4, memory: 1000 };

#[test]
fn a_container_is_measured_against_its_machine() {
    let measure = |used: Usage, before: Usage| {
        let second = Duration::from_secs(1);
        let now = Instant::now() + second;
        let mut e = Entry { last: Some((now - second, before)), ..Entry::default() };
        let mut row = Container::default();
        e.measure(&mut row, Some((now, used)), MACHINE);
        (row.cpu, row.mem_limit, row.mem_percent)
    };
    let used = |cpu_ns| Usage { cpu_ns: Some(cpu_ns), memory: 500, ..Usage::default() };
    // However few of the cores kanshi itself is allowed to use.
    assert_eq!(measure(used(2_500_000_000), used(0)), (250.0, 1000, 50.0));
    assert_eq!(measure(used(9_000_000_000), used(0)).0, 400.0);
    // The daemon may be on another machine, and says what that one has.
    let there = |cpu_ns| Usage { limit: Some(4000), cores: Some(16), ..used(cpu_ns) };
    assert_eq!(measure(there(9_000_000_000), there(0)), (900.0, 4000, 12.5));
}

#[test]
fn ports_fold_dual_stack_mappings_together() {
    let n: NetworkPart = serde_json::from_str(
        r#"{"Ports":{
            "443/tcp":[{"HostIp":"0.0.0.0","HostPort":"8443"},{"HostIp":"::","HostPort":"8443"}],
            "80/tcp":[{"HostIp":"127.0.0.1","HostPort":"80"}],
            "53/udp":[{"HostIp":"192.168.1.2","HostPort":"53"},{"HostIp":"0.0.0.0","HostPort":"53"}],
            "9000/tcp":null, "22/tcp":[]}}"#,
    )
    .unwrap();
    let port = |public, private, kind: &str, ip: &str| Port { public, private, r#type: kind.into(), ip: ip.into() };
    assert_eq!(
        ports(&n),
        [
            port(53, 53, "udp", ""),
            port(80, 80, "tcp", "127.0.0.1"),
            port(8443, 443, "tcp", ""),
            port(0, 22, "tcp", ""),
            port(0, 9000, "tcp", ""),
        ]
    );
    assert!(ports(&serde_json::from_str(r#"{"Ports":null}"#).unwrap()).is_empty());
}

#[test]
fn a_machine_without_docker_is_not_asked_every_reading() {
    let host = if cfg!(windows) { "npipe:////./pipe/kanshi-no-such-pipe" } else { "unix:///nonexistent/docker.sock" };
    let mut c = Client::new(host, "", 4);
    let r = c.sample(MACHINE);
    assert!(r.unavailable && r.error.starts_with("Docker failed: ") && r.containers.is_empty());
    let (until, _) = c.held.as_ref().unwrap();
    assert!(*until > Instant::now() + RETRY_ABSENT / 2);
    assert!(c.sample(MACHINE).unavailable);
    assert!(Client::new("ssh://nas", "", 4).sample(MACHINE).unavailable);
}

#[cfg(target_os = "linux")]
mod daemon {
    use super::*;
    use crate::testing::{TempDir, eventually};
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::{Arc, Mutex};
    use std::thread;

    /// A daemon that answers from a table and counts what it is asked.
    #[derive(Clone)]
    struct Fake(Arc<Mutex<Inner>>);
    #[derive(Default)]
    struct Inner {
        containers: BTreeMap<String, String>,
        asked: HashMap<&'static str, usize>,
        streams: Vec<UnixStream>,
        conns: Vec<UnixStream>,
        hang: bool,
        /// A container the daemon never finishes describing.
        stuck: Option<String>,
        /// One it hangs up on instead.
        dropped: Option<String>,
        /// How long describing one takes.
        slow: Duration,
        /// A container whose figures come when nobody waits for them any more.
        late: Option<String>,
        cpu: u64,
    }

    impl Fake {
        fn start(dir: &TempDir) -> (Fake, String) {
            let path = dir.path().join("docker.sock");
            let l = UnixListener::bind(&path).unwrap();
            let f = Fake(Arc::default());
            let f2 = f.clone();
            thread::spawn(move || {
                for c in l.incoming().flatten() {
                    let f = f2.clone();
                    f.0.lock().unwrap().conns.push(c.try_clone().unwrap());
                    thread::spawn(move || f.serve(c));
                }
            });
            (f, format!("unix://{}", path.display()))
        }

        fn serve(&self, mut c: UnixStream) {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                while let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head: Vec<u8> = buf.drain(..end + 4).collect();
                    let head = String::from_utf8(head).unwrap();
                    let path = head.split(' ').nth(1).unwrap();
                    let mut s = self.0.lock().unwrap();
                    let id = path.split('/').nth(3).unwrap_or("").to_string();
                    let (what, body) = if path == "/_ping" {
                        ("ping", Some("OK".to_string()))
                    } else if !path.starts_with("/v1.54/") {
                        ("wrong version", None)
                    } else if path.contains("/events") {
                        c.write_all(b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n").unwrap();
                        s.streams.push(c.try_clone().unwrap());
                        ("events", Some(String::new()))
                    } else if path.contains("/containers/json") {
                        let ids = s.containers.iter().map(|(id, details)| {
                            let state = if details.contains("exited") { "exited" } else { "running" };
                            format!(
                                r#"{{"Id":"{id}","Names":["/{id}-1"],"State":"{state}","Status":"{state} so far"}}"#
                            )
                        });
                        ("list", Some(format!("[{}]", ids.collect::<Vec<_>>().join(","))))
                    } else if path.contains("/stats") {
                        s.cpu += 1_000_000;
                        let cpu = s.cpu;
                        let memory = id.trim_start_matches(char::is_alphabetic).parse().unwrap_or(500);
                        (
                            "stats",
                            Some(format!(
                                r#"{{"cpu_stats":{{"cpu_usage":{{"total_usage":{cpu}}},"system_cpu_usage":1}},"memory_stats":{{"usage":{memory}}}}}"#
                            )),
                        )
                    } else {
                        ("inspect", s.containers.get(&id).cloned())
                    };
                    *s.asked.entry(what).or_default() += 1;
                    if s.hang || what == "inspect" && s.stuck.as_ref() == Some(&id) {
                        return;
                    }
                    if what == "inspect" && s.dropped.as_ref() == Some(&id) {
                        let _ = c.shutdown(std::net::Shutdown::Both);
                        return;
                    }
                    let slow = match what {
                        "inspect" => s.slow,
                        "stats" if s.late.as_ref() == Some(&id) => PATIENCE * 5 / 4,
                        _ => Duration::ZERO,
                    };
                    drop(s);
                    thread::sleep(slow);
                    if what == "events" {
                        return;
                    }
                    let out = match body {
                        // In chunks, the way the real one sends anything long.
                        Some(b) if what == "list" => {
                            let (x, y) = b.split_at(b.len() / 2);
                            let chunk = |s: &str| {
                                if s.is_empty() { String::new() } else { format!("{:x}\r\n{s}\r\n", s.len()) }
                            };
                            format!(
                                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{}{}0\r\n\r\n",
                                chunk(x),
                                chunk(y)
                            )
                        }
                        Some(b) => {
                            format!("HTTP/1.1 200 OK\r\nApi-Version: 1.99\r\nContent-Length: {}\r\n\r\n{b}", b.len())
                        }
                        None => "HTTP/1.1 404 Not Found\r\nContent-Length: 17\r\n\r\n{\"message\":\"no!\"}".into(),
                    };
                    if c.write_all(out.as_bytes()).is_err() {
                        return;
                    }
                }
                match c.read(&mut chunk) {
                    Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                    _ => return,
                }
            }
        }

        fn put(&self, id: &str, service: &str, state: &str, extra: &str) {
            let body = format!(
                r#"{{"Id":"{id}","Name":"/{service}-1","RestartCount":2,
                    "State":{{"Status":"{state}","Pid":0,"ExitCode":1,"Error":"secret","OOMKilled":false,
                              "StartedAt":"2024-01-01T00:00:00Z","FinishedAt":"2024-01-01T00:00:00Z"{extra}}},
                    "Config":{{"Labels":{{"com.docker.compose.service":"{service}","com.docker.compose.project":"p"}}}},
                    "HostConfig":{{"NetworkMode":"bridge","Memory":0}},"NetworkSettings":{{"Ports":{{}}}}}}"#
            );
            self.0.lock().unwrap().containers.insert(id.into(), body);
        }

        fn tell(&self, action: &str, id: &str) {
            let line = format!("{{\"Type\":\"container\",\"Action\":\"{action}\",\"Actor\":{{\"ID\":\"{id}\"}}}}\n");
            self.0.lock().unwrap().streams.last().unwrap().write_all(line.as_bytes()).unwrap();
        }

        fn asked(&self, what: &str) -> usize {
            self.0.lock().unwrap().asked.get(what).copied().unwrap_or(0)
        }
    }

    fn names(r: &Report) -> Vec<&str> {
        r.containers.iter().map(|c| c.name.as_str()).collect()
    }

    #[test]
    fn only_what_changes_is_asked_about() {
        let dir = TempDir::new();
        let (d, host) = Fake::start(&dir);
        d.put("aaa", "web", "running", "");
        d.put("bbb", "db", "running", r#","Health":{"Status":"unhealthy","FailingStreak":4}"#);
        d.put("ccc", "job", "exited", "");
        let mut c = Client::new(&host, "", 2);

        let r = c.sample(MACHINE);
        assert_eq!(r.error, "");
        assert_eq!((names(&r), r.running, r.total), (vec!["db", "web", "job"], 2, 3));
        let db = &r.containers[0];
        assert_eq!((db.health, db.failing, db.restarts, db.mem_used), (Some("unhealthy"), 4, 2, 500));
        assert_eq!((db.full_name.as_str(), db.project.as_str(), db.mem_limit), ("db-1", "p", 1000));
        assert!(db.status.starts_with("Up ") && db.status.ends_with(" (unhealthy)"), "{}", db.status);
        assert!(!serde_json::to_string(&r).unwrap().contains("secret"));

        thread::sleep(Duration::from_millis(20));
        let r = c.sample(MACHINE);
        assert!(r.containers[0].cpu > 0.0 && r.containers[1].cpu > 0.0);
        for _ in 0..5 {
            c.sample(MACHINE);
        }
        assert_eq!((d.asked("list"), d.asked("inspect"), d.asked("events")), (1, 3, 1));

        d.put("ddd", "new", "running", "");
        d.tell("create", "ddd");
        d.tell("start", "ddd");
        d.0.lock().unwrap().containers.remove("ccc");
        d.tell("destroy", "ccc");
        d.put("aaa", "web", "exited", "");
        d.tell("die", "aaa");
        eventually("the events", || names(&c.sample(MACHINE)) == ["db", "new", "web"]);
        assert_eq!((d.asked("list"), d.asked("inspect")), (1, 5), "one look per container, however many events");
        assert_eq!(d.asked("wrong version"), 0);
    }

    #[test]
    fn a_restarted_daemon_is_asked_everything_again() {
        let dir = TempDir::new();
        let (d, host) = Fake::start(&dir);
        d.put("aaa", "web", "running", "");
        let mut c = Client::new(&host, "", 2);
        assert_eq!(c.sample(MACHINE).total, 1);
        d.put("bbb", "db", "running", "");
        for s in d.0.lock().unwrap().conns.drain(..) {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        eventually("the new container", || c.sample(MACHINE).total == 2);
        assert_eq!(d.asked("list"), 2);
        c.rest();
        assert!(c.session.is_none());
    }

    #[test]
    fn a_daemon_that_hangs_is_given_up_on() {
        let dir = TempDir::new();
        let (d, host) = Fake::start(&dir);
        d.0.lock().unwrap().hang = true;
        let mut c = Client::new(&host, "", 2);
        let r = c.sample(MACHINE);
        assert_eq!((r.error.as_str(), r.unavailable), ("Docker did not answer in time.", false));
        let start = Instant::now();
        assert!(!c.sample(MACHINE).error.is_empty() && start.elapsed() < PATIENCE / 2, "nor waited for every reading");
    }

    #[test]
    fn one_container_that_cannot_be_described_does_not_hide_the_others() {
        let dir = TempDir::new();
        let (d, host) = Fake::start(&dir);
        d.put("aaa", "web", "running", "");
        d.put("bbb", "db", "running", "");
        d.put("ccc", "job", "running", "");
        d.put("ddd", "app", "running", "");
        // An answer that is not what was expected, one that never comes, and
        // a connection that is closed in its place.
        d.0.lock().unwrap().containers.insert("bbb".into(), r#"{"Name":"/db-1","RestartCount":-1}"#.into());
        d.0.lock().unwrap().stuck = Some("ccc".into());
        d.0.lock().unwrap().dropped = Some("ddd".into());
        let mut c = Client::new(&host, "", 2);
        eventually("all of them looked at", || {
            let r = c.sample(MACHINE);
            assert_eq!((r.error.as_str(), r.total, r.running), ("", 4, 4));
            names(&r) == ["bbb-1", "ccc-1", "ddd-1", "web"] && c.session.as_ref().unwrap().changed.is_empty()
        });
        let asked = d.asked("inspect");
        let r = c.sample(MACHINE);
        assert_eq!(d.asked("inspect"), asked, "nor is it tried at every reading");
        let known: Vec<bool> = r.containers.iter().map(|c| !c.no_stats).collect();
        assert_eq!((known, r.containers[0].status.as_str()), (vec![false, false, false, true], "running so far"));

        // One is looked at again when something happens to it.
        d.0.lock().unwrap().stuck = None;
        d.tell("start", "ccc");
        eventually("its details", || names(&c.sample(MACHINE)) == ["bbb-1", "ddd-1", "job", "web"]);

        // A new one is there though it cannot be described, and one that was
        // known and stops does not go on as running.
        d.put("eee", "new", "running", "");
        d.0.lock().unwrap().stuck = Some("eee".into());
        d.0.lock().unwrap().dropped = Some("aaa".into());
        d.put("aaa", "web", "exited", "");
        d.tell("create", "eee");
        d.tell("die", "aaa");
        eventually("both", || {
            let r = c.sample(MACHINE);
            names(&r) == ["bbb-1", "ddd-1", "eee-1", "job", "aaa-1"] && r.containers[4].state == "exited"
        });
    }

    #[test]
    fn a_late_answer_is_not_taken_for_another_containers() {
        let dir = TempDir::new();
        let (d, host) = Fake::start(&dir);
        ["c10", "c20", "c30", "c40"].iter().for_each(|id| d.put(id, id, "running", ""));
        d.0.lock().unwrap().late = Some("c10".into());
        let r = Client::new(&host, "", 2).sample(MACHINE);
        let used: Vec<_> = r.containers.iter().map(|c| (c.name.as_str(), c.no_stats, c.mem_used)).collect();
        assert_eq!(used, [("c10", true, 0), ("c20", false, 20), ("c30", false, 30), ("c40", false, 40)]);
    }

    #[test]
    fn many_slow_answers_do_not_hold_up_a_reading() {
        let dir = TempDir::new();
        let (d, host) = Fake::start(&dir);
        (0..20).for_each(|i| d.put(&format!("id{i:02}"), &format!("svc{i:02}"), "running", ""));
        d.0.lock().unwrap().slow = PATIENCE / 5;
        let mut c = Client::new(&host, "", 2);
        let start = Instant::now();
        let r = c.sample(MACHINE);
        assert!(start.elapsed() < 3 * PATIENCE, "{:?}", start.elapsed());
        assert_eq!((r.error.as_str(), r.total), ("", 20));
        eventually("the rest", || c.sample(MACHINE).containers.iter().all(|c| c.name.starts_with("svc")));
        assert_eq!((d.asked("list"), d.asked("inspect")), (1, 20));
    }

    #[test]
    fn a_connection_closed_while_it_was_idle_is_opened_again() {
        let dir = TempDir::new();
        let (d, host) = Fake::start(&dir);
        d.put("aaa", "web", "running", "");
        let mut c = Client::new(&host, "", 2);
        assert_eq!(c.sample(MACHINE).total, 1);
        // Only the one for questions: the events are never idle for a proxy.
        let _ = d.0.lock().unwrap().conns[0].shutdown(std::net::Shutdown::Both);
        d.put("aaa", "web", "exited", "");
        d.tell("die", "aaa");
        eventually("the event", || {
            let r = c.sample(MACHINE);
            assert_eq!(r.error, "");
            r.running == 0
        });
        assert_eq!(d.asked("list"), 1);
    }
}
