use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::spm_error::SpmError;

/// Thread-safe flag for graceful cancellation of a running routine.
///
/// Clone the flag into the signal handler (or GUI stop button) and call
/// [`request()`](Self::request) there; the running routine checks
/// [`is_requested()`](Self::is_requested) between steps and sleeps with
/// [`wait_timeout()`](Self::wait_timeout).
///
/// Backed by a condition variable rather than a bare `AtomicBool`, so a
/// shutdown request wakes sleeping waiters immediately instead of being
/// noticed at the next poll interval.
///
/// A flag can also carry a time limit, see [`with_deadline`](Self::with_deadline).
/// Everything that stops for a request stops for the limit too.
#[derive(Debug, Clone)]
pub struct ShutdownFlag {
    inner: Arc<Inner>,
    limit: Option<Limit>,
}

/// A time limit, and when it runs out.
#[derive(Debug, Clone, Copy)]
struct Limit {
    ends: Instant,
    length: Duration,
}

#[derive(Debug)]
struct Inner {
    requested: Mutex<bool>,
    cvar: Condvar,
}

impl ShutdownFlag {
    /// The process's flag for Ctrl+C: the first press requests a shutdown,
    /// so the run ends at its next wake-up with the controller torn down; a
    /// second exits at once. Installed on the first call and the same flag
    /// after, since a process can hold only one handler.
    pub fn on_ctrl_c() -> Self {
        static FLAG: std::sync::OnceLock<ShutdownFlag> = std::sync::OnceLock::new();
        FLAG.get_or_init(|| {
            let flag = ShutdownFlag::new();
            let raised = flag.clone();
            let installed = ctrlc::set_handler(move || {
                if raised.is_requested() {
                    std::process::exit(130);
                }
                eprintln!("Ctrl+C: stopping after the current step (again to exit now)");
                raised.request();
            });
            if let Err(e) = installed {
                eprintln!("warning: Ctrl+C will kill the run outright: {e}");
            }
            flag
        })
        .clone()
    }

    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                requested: Mutex::new(false),
                cvar: Condvar::new(),
            }),
            limit: None,
        }
    }

    /// This flag with a time limit from now on: the limit of a whole run,
    /// shared by every routine it is handed to, where a routine's own budget
    /// covers only that routine. Requests are shared with the flag it was
    /// made from, which keeps its own limit. Of two limits the earlier holds.
    pub fn with_deadline(&self, length: Duration) -> Self {
        let new = Instant::now()
            .checked_add(length)
            .map(|ends| Limit { ends, length });
        let limit = match (self.limit, new) {
            (Some(old), Some(new)) => Some(if old.ends <= new.ends { old } else { new }),
            (old, new) => old.or(new),
        };
        Self {
            inner: self.inner.clone(),
            limit,
        }
    }

    /// The time limit, once it has run out.
    fn expired(&self) -> Option<Duration> {
        self.limit
            .filter(|limit| Instant::now() >= limit.ends)
            .map(|limit| limit.length)
    }

    /// Request shutdown and wake every thread blocked in `wait_timeout`.
    pub fn request(&self) {
        *self.inner.requested.lock() = true;
        self.inner.cvar.notify_all();
    }

    /// Whether to stop, for a request or the time limit. [`check`](Self::check)
    /// tells the two apart.
    pub fn is_requested(&self) -> bool {
        *self.inner.requested.lock() || self.expired().is_some()
    }

    /// Wait for `ms` milliseconds, waking early to stop, with the errors of
    /// [`check`](Self::check).
    pub fn settle(&self, ms: u64) -> Result<(), SpmError> {
        self.wait_timeout(Duration::from_millis(ms));
        self.check()
    }

    /// `Err(SpmError::ShutdownRequested)` if a stop was requested,
    /// `Err(SpmError::RunLimit)` if the time limit has run out.
    pub fn check(&self) -> Result<(), SpmError> {
        if *self.inner.requested.lock() {
            return Err(SpmError::ShutdownRequested);
        }
        match self.expired() {
            Some(length) => Err(SpmError::RunLimit(length)),
            None => Ok(()),
        }
    }

    /// Reset the flag (e.g. for reuse across multiple runs).
    pub fn reset(&self) {
        *self.inner.requested.lock() = false;
    }

    /// Block for up to `timeout`, returning early if shutdown is requested or
    /// the time limit runs out.
    ///
    /// Returns `true` if the run is to stop (immediately if it already
    /// was), `false` if the full timeout elapsed. This is the interruptible
    /// replacement for `std::thread::sleep` in routine code.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let mut deadline = Instant::now() + timeout;
        if let Some(limit) = self.limit {
            deadline = deadline.min(limit.ends);
        }
        let mut requested = self.inner.requested.lock();
        while !*requested {
            if self
                .inner
                .cvar
                .wait_until(&mut requested, deadline)
                .timed_out()
            {
                return *requested || self.expired().is_some();
            }
        }
        true
    }
}

impl Default for ShutdownFlag {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_not_requested() {
        let flag = ShutdownFlag::new();
        assert!(!flag.is_requested());
    }

    #[test]
    fn request_sets_flag() {
        let flag = ShutdownFlag::new();
        flag.request();
        assert!(flag.is_requested());
    }

    #[test]
    fn reset_clears_flag() {
        let flag = ShutdownFlag::new();
        flag.request();
        flag.reset();
        assert!(!flag.is_requested());
    }

    #[test]
    fn clone_shares_state() {
        let flag = ShutdownFlag::new();
        let flag2 = flag.clone();
        flag.request();
        assert!(flag2.is_requested());
    }

    #[test]
    fn wait_timeout_elapses_when_not_requested() {
        let flag = ShutdownFlag::new();
        let start = Instant::now();
        assert!(!flag.wait_timeout(Duration::from_millis(20)));
        assert!(start.elapsed() >= Duration::from_millis(20));
    }

    #[test]
    fn wait_timeout_returns_immediately_when_already_requested() {
        let flag = ShutdownFlag::new();
        flag.request();
        let start = Instant::now();
        assert!(flag.wait_timeout(Duration::from_secs(10)));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn request_wakes_a_sleeping_waiter() {
        let flag = ShutdownFlag::new();
        let waiter = flag.clone();
        let handle = std::thread::spawn(move || {
            let start = Instant::now();
            let requested = waiter.wait_timeout(Duration::from_secs(10));
            (requested, start.elapsed())
        });
        std::thread::sleep(Duration::from_millis(50));
        flag.request();
        let (requested, waited) = handle.join().unwrap();
        assert!(requested);
        assert!(
            waited < Duration::from_secs(5),
            "waiter should wake on request, not sleep out the timeout (waited {waited:?})"
        );
    }

    #[test]
    fn thread_safety() {
        let flag = ShutdownFlag::new();
        let flag2 = flag.clone();
        let handle = std::thread::spawn(move || {
            flag2.request();
        });
        handle.join().unwrap();
        assert!(flag.is_requested());
    }
}
