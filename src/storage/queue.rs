//! The folders waiting to be walked.
//!
//! One walk covers everything in its folder, so nothing is queued that is in
//! something already queued or being walked, and queueing a folder drops the
//! ones in it. Whatever ends up doing the work takes on what was asked of the
//! folders it stands in for. A disk mounted in there is another matter: a walk
//! never enters it, so what is on it keeps its own place.
//!
//! A folder of twenty thousand folders queues them all in one go, under the
//! lock every live frame takes, so each costs a few lookups and no more.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use super::pace::Cancel;
use super::{below, join, parent};

/// Why a folder is walked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// To keep a folder somebody opened lately fresh for the next visit, while
    /// nobody is looking. It goes behind everything else and stops for it.
    #[default]
    Background,
    /// To refresh a size that is already on screen. Given up when nobody is
    /// watching any more.
    Stale,
    /// Somebody is waiting for this size: the folder has none yet, or a rescan
    /// was asked for.
    Urgent,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Job {
    /// Where it is read.
    pub path: PathBuf,
    /// The path as the host knows it.
    pub label: String,
    /// The filesystem it is on.
    pub dev: u64,
    pub kind: Kind,
    /// Read everything rather than relying on the last walk's index. That is
    /// what a rescan asked for by hand does, being the one way to notice a file
    /// that grew where the index cannot see it.
    pub full: bool,
}

impl Job {
    /// Whether a walk of this folder does for one in it.
    fn stands_in_for(&self, inside: &Job) -> bool {
        self.dev == inside.dev && self.kind.serves(inside.kind)
    }

    fn absorb(&mut self, kind: Kind, full: bool) {
        self.kind = self.kind.max(kind);
        self.full |= full;
    }
}

/// The walk under way.
pub struct Current {
    pub key: String,
    pub job: Job,
    pub cancel: Arc<Cancel>,
}

impl Current {
    /// Given up on, a walk records nothing, so it covers nothing either.
    fn covers(&self, key: &str, job: &Job) -> bool {
        // One going by the index cannot start reading everything half-way.
        self.key == key && !self.cancel.is_set() && self.job.stands_in_for(job) && (self.job.full || !job.full)
    }
}

impl Kind {
    /// Nobody should have to wait behind a walk that takes its time.
    fn serves(self, asked: Kind) -> bool {
        self != Kind::Background || asked == Kind::Background
    }
}

/// The order folders are walked in. What was asked for last comes first among
/// the urgent ones, since that is what is on screen now; the others keep their
/// turn.
type Turn = (u8, i64, usize);

#[derive(Default)]
pub struct Queue {
    /// By cache key.
    jobs: BTreeMap<String, (Turn, Job)>,
    turns: BTreeMap<Turn, String>,
    calls: i64,
    pub current: Option<Current>,
}

impl Queue {
    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    /// Queues folders, by cache key.
    pub fn add(&mut self, jobs: impl IntoIterator<Item = (String, Job)>) {
        self.calls += 1;
        for (i, (key, job)) in jobs.into_iter().enumerate() {
            let turn = match job.kind {
                Kind::Urgent => (0, -self.calls, i),
                Kind::Stale => (1, self.calls, i),
                Kind::Background => (2, self.calls, i),
            };
            if job.kind != Kind::Background {
                self.make_way();
            }
            self.add_one(key, job, turn);
        }
    }

    /// Has a background walk start over later.
    fn make_way(&mut self) {
        if self.current.as_ref().is_some_and(|c| c.job.kind == Kind::Background) {
            self.put_back();
        }
    }

    /// Has the walk under way start over if any of these folders has to do with
    /// it, since whether they are left out has changed.
    pub fn start_over(&mut self, changed: &[&String]) {
        let related = |c: &Current| changed.iter().any(|k| below(&c.key, k) || below(k, &c.key));
        if self.current.as_ref().is_some_and(related) {
            self.calls += 1;
            self.put_back();
        }
    }

    /// Stops the walk under way and puts it back, ahead of its kind.
    fn put_back(&mut self) {
        if let Some(c) = self.current.as_ref().filter(|c| !c.cancel.is_set()) {
            c.cancel.cancel();
            let (key, job) = (c.key.clone(), c.job.clone());
            let turn = (Kind::Urgent as u8 - job.kind as u8, -self.calls, 0);
            self.add_one(key, job, turn);
        }
    }

    fn add_one(&mut self, key: String, mut job: Job, mut turn: Turn) {
        let mut above = Some(&key[..]);
        while let Some(k) = above {
            if let Some(c) = self.current.as_mut().filter(|c| c.covers(k, &job)) {
                return c.job.absorb(job.kind, job.full);
            }
            if let Some((old, queued)) = self.jobs.get_mut(k).filter(|(_, q)| q.stands_in_for(&job)) {
                queued.absorb(job.kind, job.full);
                if turn < *old {
                    self.turns.remove(old);
                    *old = turn;
                    self.turns.insert(turn, k.to_string());
                }
                return;
            }
            above = parent(k);
        }
        // Nothing covers it. Background ones above it are left to run later.
        let from = join(&key, "");
        let inside = self.jobs.range(from.clone()..).take_while(|(k, _)| k.starts_with(&from));
        let inside = inside.filter(|(_, (_, q))| q.dev == job.dev).map(|(k, _)| k.clone());
        let replaced: Vec<String> = inside.chain([key.clone()]).collect();
        for (old, q) in replaced.iter().filter_map(|k| self.jobs.remove(k)) {
            self.turns.remove(&old);
            job.absorb(q.kind, q.full);
            turn = turn.min(old);
        }
        self.turns.insert(turn, key.clone());
        self.jobs.insert(key, (turn, job));
    }

    /// The kind of the next one.
    pub fn next_kind(&self) -> Option<Kind> {
        let key = self.turns.values().next()?;
        Some(self.jobs[key].1.kind)
    }

    /// Takes the next one off the queue and makes it the current one, in one
    /// step, so it is always either waiting or being walked.
    pub fn next(&mut self) -> Option<&Current> {
        let (_, key) = self.turns.pop_first()?;
        let (_, job) = self.jobs.remove(&key)?;
        self.current = Some(Current { key, job, cancel: Arc::default() });
        self.current.as_ref()
    }

    /// Gives up on every walk of one kind.
    pub fn drop_all(&mut self, kind: Kind) {
        let turns = &mut self.turns;
        self.jobs.retain(|_, (turn, job)| job.kind != kind || turns.remove(turn).is_none());
        if let Some(c) = self.current.as_ref().filter(|c| c.job.kind == kind) {
            c.cancel.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn job(kind: Kind, full: bool) -> Job {
        Job { kind, full, ..Job::default() }
    }

    fn key(path: &str) -> String {
        path.replace('/', &super::super::dir::SEPARATOR.to_string())
    }

    fn add(q: &mut Queue, kind: Kind, full: bool, paths: &[&str]) {
        q.add(paths.iter().map(|p| (key(p), job(kind, full))));
    }

    /// Everything queued, in order, as "path kind" with a ! for a full walk.
    fn list(q: &Queue) -> Vec<String> {
        assert_eq!(q.turns.len(), q.jobs.len());
        let show = |k: &String| {
            let j = &q.jobs[k].1;
            let kind = ["b", "s", "u"][j.kind as usize];
            format!("{} {kind}{}", k.replace('\\', "/"), if j.full { "!" } else { "" })
        };
        q.turns.values().map(show).collect()
    }

    use Kind::*;

    #[test]
    fn folders_go_in_the_order_they_are_wanted() {
        let mut q = Queue::default();
        add(&mut q, Background, false, &["/z"]);
        add(&mut q, Stale, false, &["/s1", "/s2"]);
        add(&mut q, Urgent, false, &["/a", "/b"]);
        add(&mut q, Stale, false, &["/s3"]);
        add(&mut q, Urgent, false, &["/c", "/d"]);
        assert_eq!(list(&q), ["/c u", "/d u", "/a u", "/b u", "/s1 s", "/s2 s", "/s3 s", "/z b"]);
        // Asked for again, a folder moves up, and never down.
        add(&mut q, Urgent, true, &["/s2", "/a"]);
        add(&mut q, Stale, false, &["/z", "/a"]);
        assert_eq!(list(&q), ["/s2 u!", "/a u!", "/c u", "/d u", "/b u", "/s1 s", "/s3 s", "/z s"]);
        assert_eq!(q.next_kind(), Some(Urgent));
        assert_eq!(q.next().unwrap().key, key("/s2"));
        assert_eq!(q.len(), 7);
    }

    #[test]
    fn one_walk_covers_what_is_in_it() {
        let mut q = Queue::default();
        add(&mut q, Stale, false, &["/a/b", "/a/c", "/ab"]);
        add(&mut q, Urgent, true, &["/a/b/x"]);
        assert_eq!(list(&q), ["/a/b u!", "/a/c s", "/ab s"], "the folder above does it, and is as wanted");
        add(&mut q, Stale, false, &["/a"]);
        assert_eq!(list(&q), ["/a u!", "/ab s"], "replaces the ones in it, in the place of the first");
        add(&mut q, Background, false, &["/a/z", "/ab/z"]);
        assert_eq!(list(&q), ["/a u!", "/ab s"]);
    }

    #[test]
    fn the_running_walk_covers_what_is_in_it() {
        let mut q = Queue::default();
        add(&mut q, Stale, false, &["/a"]);
        q.next();
        add(&mut q, Urgent, false, &["/a/b"]);
        assert_eq!(list(&q).len(), 0);
        assert_eq!(q.current.as_ref().unwrap().job.kind, Urgent);
        add(&mut q, Urgent, true, &["/a/b"]);
        assert_eq!(list(&q), ["/a/b u!"], "it cannot become a full walk part-way");
        q.next();
        q.current.as_ref().unwrap().cancel.cancel();
        add(&mut q, Urgent, false, &["/a/b/c"]);
        assert_eq!(list(&q), ["/a/b/c u"], "one that was given up on covers nothing");
    }

    #[test]
    fn a_walk_starts_over_ahead_of_its_kind() {
        let mut q = Queue::default();
        add(&mut q, Stale, true, &["/a", "/b"]);
        q.next();
        add(&mut q, Urgent, false, &["/c"]);
        q.start_over(&[&key("/b"), &key("/ab"), &key("/c/a")]);
        assert!(!q.current.as_ref().unwrap().cancel.is_set(), "none of them is in it");
        q.start_over(&[&key("/b"), &key("/a/x/y")]);
        assert!(q.current.as_ref().unwrap().cancel.is_set());
        assert_eq!(list(&q), ["/c u", "/a s!", "/b s!"]);
        q.start_over(&[&key("/a/x/y")]);
        assert_eq!(list(&q).len(), 3, "it only does so once");
        q.next();
        q.start_over(&[&key("/")]);
        assert_eq!(list(&q), ["/c u", "/a s!", "/b s!"]);
    }

    #[test]
    fn a_walk_does_not_cover_another_disk() {
        let mut q = Queue::default();
        let on = |dev, path: &str| (key(path), Job { dev, ..job(Urgent, false) });
        q.add([on(1, "/mnt"), on(1, "/usr")]);
        q.add([on(2, "/mnt/data/a"), on(2, "/mnt/data/b")]);
        assert_eq!(list(&q), ["/mnt/data/a u", "/mnt/data/b u", "/mnt u", "/usr u"]);
        q.add([on(2, "/mnt/data/a/x"), on(1, "/mnt/other")]);
        assert_eq!(list(&q), ["/mnt/data/a u", "/mnt u", "/mnt/data/b u", "/usr u"]);
        q.next();
        q.next();
        assert_eq!(q.current.as_ref().unwrap().key, key("/mnt"));
        q.add([on(2, "/mnt/data/c")]);
        assert_eq!(list(&q), ["/mnt/data/c u", "/mnt/data/b u", "/usr u"], "nor does one under way");
        q.next();
        q.add([on(1, "/mnt")]);
        assert_eq!(list(&q), ["/mnt u", "/mnt/data/b u", "/usr u"], "nor does it replace what is on it");
    }

    #[test]
    fn a_background_walk_steps_aside() {
        let mut q = Queue::default();
        add(&mut q, Background, false, &["/var", "/home"]);
        q.next();
        add(&mut q, Background, false, &["/var/lib"]);
        assert_eq!(list(&q), ["/home b"]);
        add(&mut q, Urgent, false, &["/var/lib/one", "/var/lib/two"]);
        assert!(q.current.as_ref().unwrap().cancel.is_set());
        assert_eq!(list(&q), ["/var/lib/one u", "/var/lib/two u", "/var b", "/home b"]);
        add(&mut q, Stale, false, &["/var"]);
        assert_eq!(list(&q), ["/var u", "/home b"], "taken over by one that is wanted");
    }

    #[test]
    fn stale_walks_are_dropped_when_the_room_empties() {
        let mut q = Queue::default();
        add(&mut q, Stale, false, &["/a", "/b"]);
        add(&mut q, Urgent, false, &["/c"]);
        add(&mut q, Background, false, &["/d"]);
        q.next();
        q.next();
        q.drop_all(Stale);
        assert_eq!(list(&q), ["/d b"]);
        assert!(q.current.as_ref().unwrap().cancel.is_set());
        q.next();
        q.drop_all(Stale);
        assert!(!q.current.as_ref().unwrap().cancel.is_set());
    }

    #[test]
    fn a_huge_folder_is_queued_quickly() {
        let mut q = Queue::default();
        let start = Instant::now();
        for kind in [Stale, Urgent, Stale] {
            q.add((0..20_000).map(|i| (key(&format!("/a/b/c/d{i}")), job(kind, false))));
        }
        assert_eq!(q.len(), 20_000);
        add(&mut q, Stale, false, &["/a"]);
        assert_eq!(q.len(), 1);
        // A second at most, but a busy machine can stretch that a long way.
        assert!(start.elapsed().as_secs() < 30, "{:?}", start.elapsed());
    }
}
