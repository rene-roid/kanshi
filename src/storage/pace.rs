//! Keeps a walk from being noticed.
//!
//! Low priority only matters when something else wants the machine: left to
//! itself a walk of files the kernel has cached would pin a core for a minute.
//! So it sleeps long enough, every so often, that what it uses averages out to
//! a share.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use super::Stop;
use super::dir::disk_busy;
use crate::sys::{Headroom, lock, thread_cpu};

/// Ends a walk, waking it if it sleeps.
#[derive(Default)]
pub struct Cancel {
    set: AtomicBool,
    lock: Mutex<()>,
    wake: Condvar,
}

impl Cancel {
    pub fn cancel(&self) {
        self.set.store(true, Relaxed);
        drop(lock(&self.lock));
        self.wake.notify_all();
    }

    pub fn is_set(&self) -> bool {
        self.set.load(Relaxed)
    }

    fn sleep(&self, time: Duration) {
        let guard = lock(&self.lock);
        if !self.is_set() {
            let _ = self.wake.wait_timeout_while(guard, time, |()| !self.is_set());
        }
    }
}

#[derive(Clone, Copy)]
pub enum Share<'a> {
    /// Percent of one core. Time spent waiting for the disk is free, since the
    /// core can do something else then. It can change while the walk runs.
    Cpu(&'a AtomicU32),
    /// For a walk nobody is waiting for: this much of the time, disk included,
    /// and next to nothing while the disk is busy.
    Background,
}

const BACKGROUND: f64 = 0.05;

/// How many files are looked at between two looks at the clock.
const STEP: u32 = 64;

pub struct Pace<'a> {
    cancel: &'a Cancel,
    share: Share<'a>,
    steps: u32,
    mark: Instant,
    cpu: Duration,
    slept: Duration,
    /// Seconds of rest the walk is due. Below zero it has some to spare, after
    /// waiting for the disk or a sleep that went on too long.
    owed: f64,
    headroom: Option<Headroom>,
    #[cfg(test)]
    pub taken: u32,
}

impl<'a> Pace<'a> {
    pub fn new(cancel: &'a Cancel, share: Share<'a>) -> Pace<'a> {
        Pace {
            cancel,
            share,
            steps: 0,
            mark: Instant::now(),
            cpu: thread_cpu(),
            slept: Duration::ZERO,
            owed: 0.0,
            headroom: Headroom::new(),
            #[cfg(test)]
            taken: 0,
        }
    }

    /// Called for every file and folder looked at.
    #[inline]
    pub fn step(&mut self) -> Result<(), Stop> {
        #[cfg(test)]
        {
            self.taken += 1;
        }
        self.steps += 1;
        if self.steps < STEP { Ok(()) } else { self.check() }
    }

    fn check(&mut self) -> Result<(), Stop> {
        self.steps = 0;
        if let Some(h) = &mut self.headroom {
            h.keep();
        }
        let wall = self.mark.elapsed();
        self.mark += wall;
        let (used, share, enough) = match self.share {
            Share::Cpu(percent) => {
                let cpu = thread_cpu();
                (cpu - std::mem::replace(&mut self.cpu, cpu), f64::from(percent.load(Relaxed)) / 100.0, 0.02)
            }
            Share::Background => (wall.saturating_sub(self.slept), BACKGROUND, 0.5),
        };
        self.slept = Duration::ZERO;
        if let Some(mut rest) = due(&mut self.owed, used, wall, share, enough) {
            if matches!(self.share, Share::Background) && disk_busy() {
                rest = Duration::from_secs(10);
            }
            self.cancel.sleep(rest);
            self.slept = self.mark.elapsed();
        }
        if self.cancel.is_set() { Err(Stop) } else { Ok(()) }
    }
}

/// How long to rest now, if the rest that is owed comes to `enough`. The rest
/// itself is in the next `wall`, so one that is longer or shorter than asked
/// for evens out.
fn due(owed: &mut f64, used: Duration, wall: Duration, share: f64, enough: f64) -> Option<Duration> {
    if share >= 1.0 {
        *owed = 0.0;
        return None;
    }
    *owed = (*owed + used.as_secs_f64() / share - wall.as_secs_f64()).max(-0.1);
    (*owed >= enough).then(|| Duration::from_secs_f64(owed.min(60.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Works in stretches of `cpu` and `io`, and returns the share of the time
    /// that was work when sleeps last `overshoot` longer than asked.
    fn share(share: f64, cpu: f64, io: f64, overshoot: f64) -> f64 {
        let (mut owed, mut slept, mut worked, mut total) = (0.0, 0.0, 0.0, 0.0);
        for _ in 0..20_000 {
            let wall = slept + cpu + io;
            (worked, total) = (worked + cpu, total + wall);
            let rest = due(&mut owed, Duration::from_secs_f64(cpu), Duration::from_secs_f64(wall), share, 0.02);
            slept = rest.map_or(0.0, |r| r.as_secs_f64() + overshoot);
        }
        worked / total
    }

    #[test]
    fn work_averages_out_to_the_share() {
        let near = |got: f64, want: f64| assert!((got - want).abs() < want * 0.05, "{got} is not {want}");
        near(share(0.2, 0.0001, 0.0, 0.0), 0.2);
        near(share(0.2, 0.0001, 0.0, 0.05), 0.2); // late timers are made up for
        near(share(0.1, 0.5, 0.0, 0.0), 0.1); // one long stretch
        near(share(1.0, 0.0001, 0.0, 0.0), 1.0);
        // Waiting for the disk is rest enough.
        near(share(0.2, 0.0001, 0.0009, 0.0), 0.1);
    }

    #[test]
    fn a_sleeping_walk_can_be_stopped() {
        let (cancel, percent) = (Cancel::default(), AtomicU32::new(1));
        std::thread::scope(|s| {
            let walk = s.spawn(|| {
                let mut pace = Pace::new(&cancel, Share::Cpu(&percent));
                pace.owed = 1e6;
                while pace.step().is_ok() {}
            });
            cancel.cancel();
            crate::testing::eventually("the walk to stop", || walk.is_finished());
        });
    }
}
