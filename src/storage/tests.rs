use super::*;
use crate::config::{Flags, Source};
use crate::testing::{TempDir, eventually};

fn config(root: &Path, dir: &TempDir) -> Config {
    let mut cfg =
        Config::load(Flags { file: Some(dir.path().join("kanshi.env").to_string_lossy().into()), ..Flags::default() });
    cfg.storage_roots = vec![format!("Root={}", root.display())];
    cfg.storage_cache = Some(dir.path().join("cache/sizes"));
    cfg.storage_interval = Duration::from_secs(6 * 3600);
    cfg.storage_min_rescan = Duration::ZERO;
    cfg.host_root = String::new();
    cfg.tree_depth = 2;
    cfg.settings = Settings {
        access: String::new(),
        access_source: Source::Default,
        history_days: 0.0,
        poll: Duration::from_secs(5),
        storage_exclude: vec![],
        storage_cpu: 100.0,
        storage_refresh: false,
    };
    cfg
}

fn scanner(cfg: &Config) -> Arc<Scanner> {
    let roots = Resolver::new(cfg.storage_roots.clone(), cfg.host_root.clone());
    let s = Arc::new(Scanner::new(cfg, Arc::new(roots)));
    s.watching(true);
    s
}

/// Lists a folder until nothing in it is pending and no walk is under way.
fn settled(s: &Arc<Scanner>, rel: &str) -> Listing {
    let mut last = None;
    eventually("the folder to be sized", || {
        let l = s.list(0, rel).unwrap();
        let done = l.pending == 0 && !s.status().scanning;
        last = Some(l);
        done
    });
    last.unwrap()
}

fn drained(s: &Arc<Scanner>) {
    eventually("the walks to finish", || !s.status().scanning && !lock(&s.state).walking);
}

fn dir_names(l: &Listing) -> Vec<&str> {
    l.dirs.iter().map(|d| &d.name[..]).collect()
}

#[test]
fn a_listing_sizes_its_folders_in_the_background() {
    let (disk, home) = (TempDir::new(), TempDir::new());
    disk.file("big/one", 300_000);
    disk.file("big/deep/er/two", 200_000);
    disk.file("small/x", 5000);
    disk.file("empty/none", 0);
    disk.file("top.bin", 100_000);
    disk.file("top.txt", 8000);
    let s = scanner(&config(disk.path(), &home));
    assert!(s.snapshot().roots[0].size.is_none() && !s.status().scanning, "nothing is walked before it is opened");

    let first = s.list(0, "").unwrap();
    assert_eq!((first.pending, first.dirs.len()), (3, 3));
    let l = settled(&s, "");
    assert_eq!(dir_names(&l), ["big", "small", "empty"]);
    assert!(l.dirs[0].size >= 500_000 && l.dirs[0].size < 600_000, "{l:?}");
    assert_eq!(l.files.iter().map(|f| &f.name[..]).collect::<Vec<_>>(), ["top.bin", "top.txt"]);
    assert_eq!((l.file_count, l.unreadable, l.partial), (2, 0, false));
    assert_eq!(l.size, l.file_bytes + l.dirs.iter().map(|d| d.size).sum::<u64>());
    let snap = s.snapshot();
    assert_eq!((snap.roots[0].size, &snap.roots[0].name[..]), (Some(l.size), "Root"));
    assert!(snap.status.updated_at.is_some());
    assert!(s.list(1, "").is_none());

    // Within the depth of that walk everything is known, further down it takes
    // another.
    assert_eq!(s.list(0, "big").unwrap().pending, 0);
    assert_eq!(s.list(0, "big/deep").unwrap().pending, 0);
    disk.file("big/deep/er/more/three", 50_000);
    let l = settled(&s, "big/deep/er");
    assert_eq!((l.path.as_str(), dir_names(&l)), ("big/deep/er", vec!["more"]));
}

#[test]
fn only_what_a_walk_would_reach_can_be_listed() {
    let (disk, home) = (TempDir::new(), TempDir::new());
    disk.file("a/b/file", 5000);
    disk.file("a/secret/file", 5000);
    home.file("outside/file", 5000);
    let mut cfg = config(disk.path(), &home);
    cfg.settings.storage_exclude = vec![disk.path().join("a/secret").to_string_lossy().into()];
    #[cfg(unix)]
    std::os::unix::fs::symlink(home.path().join("outside"), disk.path().join("a/link")).unwrap();
    let s = scanner(&cfg);
    let at = |rel: &str| {
        let l = s.list(0, rel).unwrap();
        (l.path, l.partial)
    };
    assert_eq!(at("a/b"), ("a/b".into(), false));
    assert_eq!(at("a//b/"), ("a/b".into(), false));
    for (rel, path) in [
        ("a/b/gone/for/good", "a/b"),
        ("a/../..", "a"),
        ("a/link", "a"),
        ("a/secret", "a"),
        ("a/b/file", "a/b"),
        ("./a", ""),
    ] {
        assert_eq!(at(rel), (path.into(), true), "{rel}");
    }
    let l = settled(&s, "a");
    assert_eq!(dir_names(&l), ["b"]);
    let whole = l.size;

    // Changed from the dashboard, the folders above it are measured again.
    settled(&s, "");
    cfg.settings.storage_exclude.clear();
    s.configure(&cfg.settings);
    let l = settled(&s, "");
    assert!(l.size > whole, "{} is not more than {whole}", l.size);
    assert_eq!(settled(&s, "a").dirs.len(), 2);
}

#[test]
fn a_root_can_be_left_out() {
    let (disk, home) = (TempDir::new(), TempDir::new());
    disk.file("a/x", 5000);
    disk.file("b/in/x", 5000);
    let mut cfg = config(disk.path(), &home);
    cfg.storage_roots.push(format!("In={}", disk.path().join("b/in").display()));
    let s = scanner(&cfg);
    let mut shown = |exclude: &[&str]| {
        let paths = exclude.iter().map(|p| disk.path().join(p).to_string_lossy().into());
        cfg.settings.storage_exclude = paths.collect();
        s.configure(&cfg.settings);
        s.snapshot().roots.into_iter().map(|r| r.name).collect::<Vec<_>>()
    };
    assert_eq!(shown(&["b/in"]), ["Root"]);
    assert_eq!(shown(&["b"]), ["Root"]);
    assert_eq!(shown(&["a", "b/in/x"]), ["Root", "In"]);
    assert!(shown(&[""]).is_empty());
    assert!(s.list(0, "").is_none() && s.rescan(0, "").is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn what_is_left_out_can_be_written_with_a_link() {
    let (disk, home) = (TempDir::new(), TempDir::new());
    disk.file("real/a/x", 5000);
    disk.file("real/secret/x", 5000);
    let link = disk.path().join("link");
    std::os::unix::fs::symlink("real", &link).unwrap();
    let mut cfg = config(&link, &home);
    cfg.settings.storage_exclude = vec![link.join("secret").to_string_lossy().into()];
    assert_eq!(dir_names(&settled(&scanner(&cfg), "")), ["a"]);
}

#[test]
fn what_is_left_out_can_change_during_a_walk() {
    let (disk, home) = (TempDir::new(), TempDir::new());
    disk.file("a/x", 5000);
    disk.file("a/secret/x", 900_000);
    let mut cfg = config(disk.path(), &home);
    let mut exclude = |folder: &str| {
        cfg.settings.storage_exclude = vec![disk.path().join(folder).to_string_lossy().into()];
        cfg.clone()
    };
    let mut without = exclude("a/secret");
    without.storage_cache = Some(home.path().join("another/sizes"));
    let right = settled(&scanner(&without), "").size;

    // The walk has its list, and waits for the index until it is let go.
    let s = scanner(&exclude("none"));
    let change_during_a_walk = |to: Config| {
        let index = lock(&s.index);
        s.list(0, "").unwrap();
        eventually("the walk to start", || s.status().current.is_some());
        thread::sleep(Duration::from_millis(100));
        s.configure(&to.settings);
        drop(index);
    };
    change_during_a_walk(exclude("a/secret"));
    assert_eq!(settled(&s, "").size, right);

    s.configure(&exclude("none").settings);
    change_during_a_walk(exclude("a"));
    drained(&s);
    let key = roots::key(&disk.path().join("a").to_string_lossy());
    assert_eq!(lock(&s.cache).get(&key), None, "it was measured all the same");
}

#[test]
fn sizes_are_measured_again_when_they_are_old_or_asked_for() {
    let (disk, home) = (TempDir::new(), TempDir::new());
    disk.file("a/x", 100_000);
    let mut cfg = config(disk.path(), &home);
    let s = scanner(&cfg);
    let before = settled(&s, "").size;
    disk.file("a/y", 100_000);
    fs::create_dir(disk.path().join("new")).unwrap();
    assert_eq!(s.list(0, "").unwrap().dirs[0].size, before, "it comes from the cache");
    s.rescan(0, "").unwrap();
    drained(&s);
    let after = settled(&s, "");
    assert!(after.size >= before + 100_000);
    assert!(after.prev.prev.is_none(), "too soon to say it has grown");

    // One removed is forgotten, so another of its name starts afresh.
    fs::remove_dir_all(disk.path().join("a")).unwrap();
    assert_eq!(dir_names(&settled(&s, "")), ["new"]);
    disk.file("a/x", 5000);
    assert_eq!(s.list(0, "").unwrap().pending, 1);
    settled(&s, "");
    s.close();

    cfg.storage_min_rescan = Duration::from_secs(60);
    cfg.storage_interval = Duration::from_secs(1);
    let s = scanner(&cfg);
    assert_eq!(s.list(0, "").unwrap().pending, 0, "sizes survive a restart");
    let updated = s.status().updated_at;
    assert!(!s.rescan(0, "").unwrap().scanning, "measured a moment ago");
    thread::sleep(Duration::from_millis(2100));
    eventually("a stale size to be measured again", || {
        let l = s.list(0, "").unwrap();
        l.pending == 0 && s.status().updated_at != updated
    });
}

/// No walk comes of it that would tell the folders above.
#[test]
fn a_rescan_of_a_folder_with_only_files_counts_above() {
    let (disk, home) = (TempDir::new(), TempDir::new());
    for i in 0..600 {
        fs::create_dir_all(disk.path().join(format!("all/{i}"))).unwrap();
    }
    let old = disk.file("all/0/old", 5000);
    let write = |n: usize| {
        let mut f = fs::File::options().append(true).open(&old).unwrap();
        std::io::Write::write_all(&mut f, &vec![7; n]).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(90 * 86_400)).unwrap();
    };
    write(1);
    thread::sleep(walk::RACY + Duration::from_millis(100)); // or it is read again anyway
    let s = scanner(&config(disk.path(), &home));
    let before = settled(&s, "").size;
    write(900_000);
    s.rescan(0, "all/0").unwrap();
    let key = roots::key(&disk.path().join("all").to_string_lossy());
    let known = lock(&s.cache).get(&key).unwrap();
    lock(&s.cache).put(&key, Sized { at: known.at - 86_400, ..known });
    s.list(0, "").unwrap();
    drained(&s);
    assert!(settled(&s, "").size > before + 800_000);
}

#[test]
fn sizes_from_the_future_are_measured_again() {
    let (disk, home) = (TempDir::new(), TempDir::new());
    disk.file("a/x", 5000);
    let mut cfg = config(disk.path(), &home);
    cfg.storage_min_rescan = Duration::from_secs(60);
    let s = scanner(&cfg);
    let before = settled(&s, "").dirs[0].size;
    let key = roots::key(&disk.path().join("a").to_string_lossy());
    let ahead = || {
        let mut cache = lock(&s.cache);
        let size = cache.get(&key).unwrap();
        cache.put(&key, Sized { at: size.at + 30 * 86_400, ..size });
    };
    let known = || lock(&s.cache).get(&key).unwrap().size;
    ahead();
    disk.file("a/y", 100_000);
    s.list(0, "").unwrap();
    drained(&s);
    let after = known();
    assert!(after > before);

    ahead();
    disk.file("a/z", 100_000);
    s.rescan(0, "").unwrap();
    drained(&s);
    assert!(known() > after);
}

#[cfg(debug_assertions)]
#[test]
fn a_walk_that_panics_is_not_the_last_one() {
    let (disk, home) = (TempDir::new(), TempDir::new());
    disk.file("a/b/x", 5000);
    disk.file("c/x", 5000);
    let s = scanner(&config(disk.path(), &home));
    // So long ago that working out how long panics, in a debug build.
    let bad = roots::key(&disk.path().join("a/b").to_string_lossy());
    lock(&s.cache).put(&bad, Sized { at: i64::MIN, ..Sized::default() });
    s.list(0, "").unwrap();
    drained(&s);
    let l = s.list(0, "").unwrap();
    assert_eq!((l.pending, l.unreadable), (0, 1), "only one fails, and it is not tried again right away");
    assert!(!s.status().scanning && l.dirs.iter().any(|d| d.size > 0));
    lock(&s.cache).remove(&bad);
    s.rescan(0, "").unwrap();
    drained(&s);
    assert_eq!(settled(&s, "").unreadable, 0);
}

#[test]
fn a_cache_that_cannot_be_saved_says_so() {
    let (disk, home) = (TempDir::new(), TempDir::new());
    disk.file("a/x", 5000);
    let s = scanner(&config(disk.path(), &home));
    fs::remove_dir_all(home.path().join("cache")).unwrap();
    home.file("cache", 1);
    settled(&s, "");
    eventually("the error", || s.status().error.is_some_and(|e| e.starts_with("storage cache")));
    fs::remove_file(home.path().join("cache")).unwrap();
    disk.file("b/x", 5000);
    settled(&s, "");
    eventually("the error to clear", || s.status().error.is_none());
    assert!(home.path().join("cache/sizes").exists());
}

#[cfg(unix)]
#[test]
fn folders_that_cannot_be_entered_are_counted() {
    use std::os::unix::fs::PermissionsExt;
    let (disk, home) = (TempDir::new(), TempDir::new());
    disk.file("a/x", 5000);
    disk.file("a/b/locked/x", 5000);
    let locked = disk.path().join("a/b/locked");
    let mode = |m| fs::set_permissions(&locked, fs::Permissions::from_mode(m)).unwrap();
    mode(0);
    if fs::read_dir(&locked).is_ok() {
        return; // root goes where it likes
    }
    let s = scanner(&config(disk.path(), &home));
    let (l, inside) = (settled(&s, ""), settled(&s, "a/b/locked"));
    // It lists what is in it, and that is all.
    mode(0o444);
    s.rescan(0, "").unwrap();
    drained(&s);
    let (listed, names) = (settled(&s, "").unreadable, settled(&s, "a/b/locked").unreadable);
    mode(0o755);
    assert_eq!((l.unreadable, inside.path.as_str(), inside.partial), (1, "a/b", true));
    assert_eq!((listed, names), (1, 1));
    s.rescan(0, "").unwrap();
    drained(&s);
    assert_eq!(settled(&s, "").unreadable, 0);
}

#[cfg(target_os = "linux")]
#[test]
fn a_folder_that_reads_only_in_part_says_so() {
    let disk = TempDir::new();
    let fill = |n: usize| (0..n).for_each(|i| drop(disk.file(&format!("a/{i}{}", "-".repeat(200)), 1)));
    let read = |visit: &mut dyn FnMut()| {
        let dir = Dir::open(&disk.path().join("a")).unwrap();
        let read = Reader::new().read(&dir, |_| {
            visit();
            Ok(true)
        });
        read.unwrap().unwrap()
    };
    // More than it is told about at once, and then there is no more to tell.
    fill(1000);
    assert!(read(&mut || ()));
    let mut gone = false;
    assert!(!read(&mut || {
        if !std::mem::replace(&mut gone, true) {
            fs::remove_dir_all(disk.path().join("a")).unwrap();
        }
    }));
}

#[test]
fn folders_opened_lately_are_kept_fresh_for_the_next_visit() {
    let (disk, home) = (TempDir::new(), TempDir::new());
    disk.file("a/x", 5000);
    let mut cfg = config(disk.path(), &home);
    cfg.storage_interval = Duration::from_secs(4);
    cfg.settings.storage_refresh = true;
    let s = scanner(&cfg);
    assert_eq!(s.tend(), None, "somebody is looking");
    let before = settled(&s, "").dirs[0].size;
    s.watching(false);
    drained(&s);
    assert!(lock(&s.cache).get(&roots::key(&disk.path().join("a").to_string_lossy())).is_some());
    s.save();
    assert!(s.tend().is_some_and(|d| d.as_secs() > 0));
    disk.file("a/y", 100_000);
    thread::sleep(Duration::from_millis(4100));
    lock(&s.state).due = 0;
    if !dir::disk_busy() {
        s.tend();
        drained(&s);
        assert!(s.list(0, "").unwrap().dirs[0].size >= before + 100_000);
    }
    cfg.settings.storage_refresh = false;
    s.configure(&cfg.settings);
    assert_eq!(s.tend(), None);
}

#[test]
fn switching_refresh_off_drops_what_it_had_queued() {
    let (disk, home) = (TempDir::new(), TempDir::new());
    disk.file("a/x", 5000);
    let mut cfg = config(disk.path(), &home);
    cfg.settings.storage_refresh = true;
    let s = scanner(&cfg);
    lock(&s.state).walking = true; // so nothing takes it off the queue
    s.enqueue(s.refreshable(vec![roots::key(&disk.path().join("a").to_string_lossy())]));
    s.configure(&cfg.settings);
    assert!(s.status().scanning);
    lock(&s.state).walking = false; // as when the disk is too busy
    assert_eq!((s.status().scanning, s.status().queued), (false, 1));
    cfg.settings.storage_refresh = false;
    s.configure(&cfg.settings);
    assert!(!s.status().scanning);
}

/// None of these takes long enough for a rest of its own.
#[cfg(target_os = "linux")]
#[test]
fn small_folders_add_up_to_a_rest() {
    let (disk, home) = (TempDir::new(), TempDir::new());
    for i in 0..300 {
        disk.file(&format!("{i}/x"), 1);
    }
    let mut cfg = config(disk.path(), &home);
    let s = scanner(&cfg);
    settled(&s, "");
    cfg.settings.storage_cpu = 1.0;
    s.configure(&cfg.settings);
    s.rescan(0, "").unwrap();
    thread::sleep(Duration::from_millis(150));
    assert!(s.status().scanning, "1% of a core would take it seconds");
    cfg.settings.storage_cpu = 100.0;
    s.configure(&cfg.settings);
    drained(&s);
}

#[test]
fn keys_know_what_they_are_in() {
    let k = |s: &str| if cfg!(windows) { format!("c:{}", s.replace('/', "\\")) } else { s.to_string() };
    assert_eq!(parent(&k("/a/b")), Some(&k("/a")[..]));
    assert_eq!(parent(&k("/a")), Some(&k("/")[..]));
    assert_eq!(parent(&k("/")), None);
    assert_eq!((join(&k("/"), "a"), join(&k("/a"), "b")), (k("/a"), k("/a/b")));
    assert!(below(&k("/a"), &k("/a/b")) && below(&k("/"), &k("/a")) && below(&k("/a"), &k("/a")));
    assert!(!below(&k("/a"), &k("/ab")) && !below(&k("/a/b"), &k("/a")));
}

/* ── the walk and its index ─────────────────────────────────────────────── */

#[cfg(target_os = "linux")]
mod index_walks {
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::FileExt;
    use std::time::SystemTime;

    use super::*;

    struct Bench {
        disk: TempDir,
        _home: TempDir,
        store: index::Store,
        racy: Duration,
        doubt: u64,
        excluded: Vec<String>,
        /// The index cannot be written.
        warns: bool,
    }

    impl Bench {
        fn new() -> Bench {
            let home = TempDir::new();
            let store = index::Store::new(&home.path().join("cache"));
            let disk = TempDir::new();
            assert!(dir::keeps_ctime(&Dir::open(disk.path()).unwrap()), "point TMPDIR at ext4, xfs, btrfs or tmpfs");
            Bench { disk, _home: home, store, racy: Duration::ZERO, doubt: u64::MAX, excluded: vec![], warns: false }
        }

        /// Walks and returns the result and how many things were looked at.
        fn walk_with(&mut self, full: bool, keep: bool) -> (Vec<Node>, u32) {
            self.walk_in("", full, keep)
        }

        fn walk_in(&mut self, rel: &str, full: bool, keep: bool) -> (Vec<Node>, u32) {
            // The kernel stamps changes with a clock that ticks every few
            // milliseconds, and nothing here may fall in the same tick.
            thread::sleep(Duration::from_millis(15));
            let (cancel, progress, cpu) = (Cancel::default(), AtomicU64::new(0), AtomicU32::new(100));
            let mut meter = Meter::new();
            let mut w = Walk {
                depth: 3,
                excluded: &self.excluded,
                progress: &progress,
                pace: Pace::new(&cancel, Share::Cpu(&cpu), &mut meter),
                racy: self.racy,
                doubt: self.doubt,
                index: keep.then_some(&mut self.store),
                warn: &|e| assert!(self.warns, "{e}"),
            };
            let Ok(nodes) = w.run(&self.disk.path().join(rel), full) else { panic!("the walk failed") };
            let taken = w.pace.taken;
            assert_eq!(progress.load(Relaxed), nodes[0].size);
            thread::sleep(Duration::from_millis(15));
            (nodes, taken)
        }

        fn walk(&mut self) -> (Vec<Node>, u32) {
            self.walk_with(false, true)
        }

        /// What a walk without any index makes of it.
        fn truth(&mut self) -> Vec<Node> {
            self.walk_with(true, false).0
        }

        /// Enough folders for an index to be kept.
        fn fill(&self, folders: usize, files: usize) {
            for i in 0..folders {
                for f in 0..files {
                    self.old_file(&format!("d{}/e{i}/f{f}", i % 20), 5000);
                }
            }
        }

        /// A file that was written long ago.
        fn old_file(&self, rel: &str, n: usize) {
            self.disk.file(rel, n);
            self.age(rel);
        }

        fn age(&self, rel: &str) {
            let then = SystemTime::now() - Duration::from_secs(90 * 86_400);
            File::options().write(true).open(self.at(rel)).unwrap().set_modified(then).unwrap();
        }

        fn at(&self, rel: &str) -> PathBuf {
            self.disk.path().join(rel)
        }
    }

    #[test]
    fn an_unchanged_tree_is_not_read_again() {
        let mut b = Bench::new();
        b.fill(700, 10);
        let (first, looked) = b.walk();
        assert!(looked > 7700, "{looked}");
        assert_eq!((first[0].dirs, first.len()), (721, 721));
        let (second, looked) = b.walk();
        assert_eq!(first, second);
        // Every folder is looked at from the one above, and none of the files.
        assert!(looked < 1500, "{looked}");

        b.old_file("d3/e3/new", 9000);
        let (third, looked) = b.walk();
        assert_eq!(third, b.truth());
        assert!(third[0].size > second[0].size && looked < 1520, "{looked}");
        assert!(b.walk_with(true, true).1 > 7700, "a full walk reads everything");
    }

    #[test]
    fn files_that_may_be_growing_are_always_looked_at() {
        let mut b = Bench::new();
        b.fill(600, 1);
        b.disk.file("logs/app.log", 5000);
        b.walk();
        let mut log = OpenOptions::new().append(true).open(b.at("logs/app.log")).unwrap();
        log.write_all(&[7; 90_000]).unwrap();
        assert_eq!(b.walk().0, b.truth());
        // Another name for it changes how it is counted.
        fs::hard_link(b.at("logs/app.log"), b.at("d0/other")).unwrap();
        assert_eq!(b.walk().0, b.truth());
        // Too many to list, so the folder is read every time.
        for i in 0..50 {
            b.disk.file(&format!("busy/{i}"), 5000);
        }
        b.walk();
        OpenOptions::new().append(true).open(b.at("busy/49")).unwrap().write_all(&[7; 90_000]).unwrap();
        assert_eq!(b.walk().0, b.truth());
        // Small and old, but with room to grow into.
        b.old_file("vm/disk.img", 5000);
        let image = OpenOptions::new().write(true).open(b.at("vm/disk.img")).unwrap();
        image.set_len(2 << 30).unwrap();
        b.age("vm/disk.img");
        b.walk();
        image.write_all_at(&[7; 90_000], 1 << 30).unwrap();
        assert_eq!(b.walk().0, b.truth());
    }

    #[test]
    fn a_file_that_gains_a_name_is_counted_once() {
        let mut b = Bench::new();
        b.fill(600, 1);
        b.old_file("d1/e1/large", 3_000_000);
        b.old_file("d2/e2/linked", 1_000_000);
        fs::hard_link(b.at("d2/e2/linked"), b.at("d9/e9/linked")).unwrap();
        let before = b.walk().0[0].size;
        assert!((8_000_000..10_000_000).contains(&before), "{before}");
        // Its folder does not change, only the one the new name is in.
        fs::hard_link(b.at("d1/e1/large"), b.at("d15/large")).unwrap();
        fs::hard_link(b.at("d2/e2/linked"), b.at("d16/linked")).unwrap();
        let (after, _) = b.walk();
        assert_eq!(after, b.truth());
        assert_eq!(after[0].size, before);
        // The first name goes, and another one counts.
        fs::remove_file(b.at("d1/e1/large")).unwrap();
        fs::remove_file(b.at("d2/e2/linked")).unwrap();
        assert_eq!(b.walk().0, b.truth());
    }

    #[test]
    fn a_file_that_gains_a_name_in_a_large_tree_is_counted_once() {
        let mut b = Bench::new();
        for i in 0..20_500 {
            fs::create_dir_all(b.at(&format!("d{}/e{i}", i % 20))).unwrap();
        }
        b.old_file("d1/e1/large", 3_000_000);
        let before = b.walk().0[0].size;
        fs::hard_link(b.at("d1/e1/large"), b.at("d15/large")).unwrap();
        assert_eq!(b.walk().0[0].size, before);
    }

    #[test]
    fn what_may_count_twice_does_not_add_up() {
        let mut b = Bench::new();
        b.doubt = walk::DOUBT;
        b.fill(600, 1);
        b.old_file("films/one", 4_000_000);
        for i in 0..8 {
            b.old_file(&format!("photos/{i}/old"), 35_000);
        }
        let before = b.walk().0[0].size;
        let mut over = Vec::new();
        // Each is 0.4% of it all, so none is worth walking it all again for.
        for i in 0..8 {
            fs::create_dir_all(b.at(&format!("backup/{i}"))).unwrap();
            fs::hard_link(b.at(&format!("photos/{i}/old")), b.at(&format!("backup/{i}/old"))).unwrap();
            over.push(b.walk().0[0].size - before);
        }
        assert!(over[0] > 0 && over.iter().all(|n| *n < before / 200), "{over:?}");
    }

    /// A new name for every file, every night. With nothing counted twice it
    /// takes no second walk.
    #[test]
    fn a_row_of_backups_is_walked_once() {
        for rel in ["all/s0", "all"] {
            let mut b = Bench::new();
            b.doubt = walk::DOUBT;
            let folder = |s: &str, i: usize| format!("all/{s}/d{}/e{i}", i % 20);
            let back_up = |b: &Bench| {
                for i in 0..600 {
                    fs::create_dir_all(b.at(&folder("s0", i))).unwrap();
                    for f in ["f", "g"] {
                        let [from, to] = ["s1", "s0"].map(|s| b.at(&folder(s, i)).join(f));
                        fs::hard_link(from, to).unwrap();
                    }
                }
            };
            for i in 0..600 {
                b.old_file(&format!("{}/f", folder("s1", i)), 5000);
                b.old_file(&format!("{}/g", folder("s1", i)), 5000);
            }
            back_up(&b);
            b.walk_in(rel, false, true);
            for night in 0..3 {
                fs::remove_dir_all(b.at("all/s1")).unwrap();
                fs::rename(b.at("all/s0"), b.at("all/s1")).unwrap();
                back_up(&b);
                let (found, looked) = b.walk_in(rel, false, true);
                let (truth, all) = b.walk_in(rel, true, false);
                assert_eq!(found, truth);
                // It may go through the index twice, but not through the files.
                assert!(looked < all * 3 / 2, "{rel}, night {night}: {looked}, and there are {all}");
            }
        }
    }

    /// Written to in place, an old file is only noticed by a full walk.
    #[test]
    fn what_a_full_walk_finds_is_not_lost_on_the_folders_above() {
        let mut b = Bench::new();
        b.fill(600, 1);
        b.old_file("d1/deep/er/old", 5000);
        let before = b.walk().0[0].size;
        let mut old = OpenOptions::new().append(true).open(b.at("d1/deep/er/old")).unwrap();
        old.write_all(&[7; 90_000]).unwrap();
        drop(old);
        b.age("d1/deep/er/old");
        assert_eq!(b.walk().0[0].size, before);
        b.walk_in("d1/deep", true, true);
        let after = b.walk().0;
        assert!(after[0].size > before);
        assert_eq!(after, b.truth());
    }

    /// Which is when a rescan is asked for.
    #[test]
    fn what_a_full_walk_finds_is_not_lost_on_a_full_disk() {
        let mut b = Bench::new();
        b.fill(600, 1);
        let before = b.walk().0[0].size;
        let mut old = OpenOptions::new().append(true).open(b.at("d1/e1/f0")).unwrap();
        old.write_all(&[7; 90_000]).unwrap();
        drop(old);
        b.age("d1/e1/f0");
        let index = fs::read_dir(b._home.path().join("cache.idx")).unwrap().next().unwrap().unwrap().path();
        std::os::unix::fs::symlink("/dev/full", index.with_extension("tmp")).unwrap();
        b.warns = true;
        let found = b.walk_with(true, true).0;
        assert!(found[0].size > before);
        assert_eq!(b.walk().0, found);
    }

    #[test]
    fn a_folder_that_just_changed_is_read_again() {
        let mut b = Bench::new();
        b.racy = Duration::from_secs(3600);
        b.fill(600, 5);
        b.walk();
        assert!(b.walk().1 > 3600, "all of it is too recent to rely on");
    }

    #[test]
    fn what_is_left_out_can_change_between_walks() {
        let mut b = Bench::new();
        b.fill(600, 1);
        b.walk();
        b.excluded = vec![roots::key(&b.at("d3").to_string_lossy()), roots::key(&b.at("d4/e4").to_string_lossy())];
        let out = b.walk().0;
        assert_eq!(out, b.truth());
        assert_eq!(out[0].dirs, 621 - 31 - 1);
        assert_eq!(b.walk().0, out);
        b.excluded.clear();
        assert_eq!(b.walk().0, b.truth());
    }

    #[test]
    fn a_damaged_index_only_costs_time() {
        let mut b = Bench::new();
        b.fill(3000, 1);
        let first = b.walk().0;
        let dir = b._home.path().join("cache.idx");
        let file = fs::read_dir(dir).unwrap().next().unwrap().unwrap().path();
        let raw = fs::read(&file).unwrap();
        for at in [20, raw.len() / 2, raw.len() - 5] {
            let mut bad = raw.clone();
            bad[at] ^= 0x55;
            fs::write(&file, &bad).unwrap();
            assert_eq!(b.walk().0, first);
            fs::write(&file, &raw[..at]).unwrap();
            assert_eq!(b.walk().0, first);
        }
    }

    /// Changes a tree at random and checks each time that going by the index
    /// finds exactly what reading everything does.
    #[test]
    fn a_walk_from_the_index_finds_what_a_full_one_would() {
        let mut b = Bench::new();
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut random = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        b.fill(520, 1);
        b.walk();
        let (mut dirs, mut files, mut made): (Vec<String>, Vec<String>, u32) = (vec![], vec![], 0);
        dirs.extend((0..20).map(|i| format!("d{i}")));
        dirs.extend((0..520).map(|i| format!("d{}/e{i}", i % 20)));
        for round in 0..25 {
            for _ in 0..random(40) {
                made += 1;
                let dir = dirs[random(dirs.len())].clone();
                let file = files.get(random(files.len().max(1))).cloned();
                let name = format!("{dir}/n{made}");
                match (random(10), file) {
                    (0, _) => {
                        fs::create_dir_all(b.at(&name)).unwrap();
                        dirs.push(name);
                    }
                    (1, _) if made % 3 == 0 => {
                        fs::remove_dir_all(b.at(&dir)).unwrap();
                        dirs.retain(|d| !below(&dir, d));
                        files.retain(|f| !below(&dir, f));
                    }
                    (2, _) if !below(&dir, "d0") => {
                        let to = format!("d0/n{made}");
                        if fs::rename(b.at(&dir), b.at(&to)).is_ok() {
                            let moved = |s: &mut String| {
                                if below(&dir, s) {
                                    *s = format!("{to}{}", &s[dir.len()..]);
                                }
                            };
                            dirs.iter_mut().for_each(moved);
                            files.iter_mut().for_each(moved);
                        }
                    }
                    (3, Some(f)) => {
                        fs::remove_file(b.at(&f)).unwrap();
                        files.retain(|x| *x != f);
                    }
                    (4, Some(f)) => {
                        let name = name + if f.ends_with("old") { "old" } else { "" };
                        fs::rename(b.at(&f), b.at(&name)).unwrap();
                        files.retain(|x| *x != f);
                        files.push(name);
                    }
                    (5 | 6, Some(f)) => {
                        let name = name + if f.ends_with("old") { "old" } else { "" };
                        fs::hard_link(b.at(&f), b.at(&name)).unwrap();
                        files.push(name);
                    }
                    // An old one that grows is only noticed by a full walk.
                    (7, Some(f)) if !f.ends_with("old") => {
                        let mut f = OpenOptions::new().append(true).open(b.at(&f)).unwrap();
                        f.write_all(&vec![7; 1 + random(50_000)]).unwrap();
                    }
                    (n, _) if n % 2 == 0 => {
                        b.disk.file(&name, 1 + random(50_000));
                        files.push(name);
                    }
                    _ => {
                        b.old_file(&format!("{name}old"), 1 + random(50_000));
                        files.push(format!("{name}old"));
                    }
                }
                if !dirs.iter().any(|d| d == "d0") {
                    fs::create_dir_all(b.at("d0")).unwrap();
                    dirs.push("d0".into());
                }
            }
            let (found, _) = b.walk();
            let truth = b.truth();
            let wrong: Vec<_> = found.iter().zip(&truth).filter(|(a, b)| a != b).take(5).collect();
            assert!(wrong.is_empty() && found.len() == truth.len(), "round {round}: {wrong:#?}");
        }
    }
}
