//! The few things the standard library has no word for, once per platform.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

/// Writes one line to stderr, where Docker and systemd pick it up.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        // One write, so lines from two threads never mix; and a closed
        // stderr is no reason to die.
        let _ = std::io::stderr().write_all(format!("kanshi: {}\n", format_args!($($arg)*)).as_bytes());
    }};
}

/// Locks a mutex whether or not a thread panicked while holding it: a bug in
/// one request must not take every later one down with it.
pub fn lock<T: ?Sized>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
