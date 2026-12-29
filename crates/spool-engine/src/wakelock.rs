//! Best-effort Termux wake-lock lifecycle guard with idle auto-release.

use std::fmt;
use std::time::{Duration, Instant};

#[cfg(target_os = "android")]
use crate::process::{self, CommandSpec};

/// Continuous idle duration after which a held wake lock is released.
pub const IDLE_RELEASE_DURATION: Duration = Duration::from_secs(120);

#[cfg(target_os = "android")]
const WAKE_LOCK_TIMEOUT: Duration = Duration::from_secs(3);

/// Backend hook invoked when [`TermuxWakeLock`] transitions between released and held.
pub trait WakeLockBackend: fmt::Debug + Send {
    /// Acquires the underlying wake lock (best-effort, must not fail jobs).
    fn acquire(&mut self);
    /// Releases the underlying wake lock (best-effort, must not fail jobs).
    fn release(&mut self);
}

/// Default OS backend: invokes `termux-wake-lock` / `termux-wake-unlock` on Android
/// and acts as a no-op elsewhere.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultWakeLockBackend;

#[cfg(target_os = "android")]
fn run_termux_wake_cmd(program: &str) {
    let mut spec = CommandSpec::new(program, Vec::new());
    spec.timeout = WAKE_LOCK_TIMEOUT;
    drop(process::run_command(&spec, None));
}

impl WakeLockBackend for DefaultWakeLockBackend {
    fn acquire(&mut self) {
        #[cfg(target_os = "android")]
        run_termux_wake_cmd("termux-wake-lock");
    }

    fn release(&mut self) {
        #[cfg(target_os = "android")]
        run_termux_wake_cmd("termux-wake-unlock");
    }
}

/// Holds a Termux wake lock while jobs are active or pending, releasing it after
/// [`IDLE_RELEASE_DURATION`] of continuous idleness or on [`Drop`].
#[derive(Debug)]
pub struct TermuxWakeLock<B: WakeLockBackend = DefaultWakeLockBackend> {
    held: bool,
    idle_since: Option<Instant>,
    backend: B,
}

impl Default for TermuxWakeLock<DefaultWakeLockBackend> {
    fn default() -> Self {
        Self::new()
    }
}

impl TermuxWakeLock<DefaultWakeLockBackend> {
    /// Creates a new released wake-lock guard using [`DefaultWakeLockBackend`].
    #[must_use]
    pub const fn new() -> Self {
        Self::with_backend(DefaultWakeLockBackend)
    }
}

impl<B: WakeLockBackend> TermuxWakeLock<B> {
    /// Creates a new released wake-lock guard backed by `backend`.
    #[must_use]
    pub const fn with_backend(backend: B) -> Self {
        Self {
            held: false,
            idle_since: None,
            backend,
        }
    }

    /// Returns `true` while the wake lock is currently held.
    #[must_use]
    pub const fn is_held(&self) -> bool {
        self.held
    }

    /// Returns the instant the guard entered the idle state while still held, if any.
    #[must_use]
    pub const fn idle_since(&self) -> Option<Instant> {
        self.idle_since
    }

    /// Acquires the wake lock if inactive and clears any pending idle timer.
    pub fn acquire(&mut self) {
        self.idle_since = None;
        if !self.held {
            self.held = true;
            self.backend.acquire();
        }
    }

    /// Releases the wake lock immediately if held and clears any pending idle timer.
    pub fn release(&mut self) {
        self.idle_since = None;
        if self.held {
            self.held = false;
            self.backend.release();
        }
    }

    /// Updates wake-lock state from the current active/pending job count at `now`.
    ///
    /// Acquires immediately when `active_jobs > 0`. When `active_jobs == 0`, starts
    /// an idle timer and releases only after [`IDLE_RELEASE_DURATION`] has elapsed.
    pub fn on_activity_changed(&mut self, active_jobs: usize, now: Instant) {
        if active_jobs > 0 {
            self.acquire();
            return;
        }
        if !self.held {
            self.idle_since = None;
            return;
        }
        match self.idle_since {
            None => self.idle_since = Some(now),
            Some(since) => {
                if now.saturating_duration_since(since) >= IDLE_RELEASE_DURATION {
                    self.release();
                }
            }
        }
    }
}

impl<B: WakeLockBackend> Drop for TermuxWakeLock<B> {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, Default, Clone)]
    struct CountingBackend {
        acquires: Arc<AtomicUsize>,
        releases: Arc<AtomicUsize>,
    }

    impl CountingBackend {
        fn counts(&self) -> (usize, usize) {
            (
                self.acquires.load(Ordering::SeqCst),
                self.releases.load(Ordering::SeqCst),
            )
        }
    }

    impl WakeLockBackend for CountingBackend {
        fn acquire(&mut self) {
            self.acquires.fetch_add(1, Ordering::SeqCst);
        }

        fn release(&mut self) {
            self.releases.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test anchors a single Instant baseline for deterministic duration offsets"
    )]
    fn base_instant() -> Instant {
        Instant::now()
    }

    #[test]
    fn acquires_on_active_job_and_deduplicates() {
        let backend = CountingBackend::default();
        let mut guard = TermuxWakeLock::with_backend(backend.clone());
        let t0 = base_instant();

        assert!(!guard.is_held());
        assert_eq!(backend.counts(), (0, 0));

        // Idle when already released is a no-op.
        guard.on_activity_changed(0, t0);
        assert!(!guard.is_held());
        assert_eq!(guard.idle_since(), None);
        assert_eq!(backend.counts(), (0, 0));

        // First active job acquires once.
        guard.on_activity_changed(1, t0);
        assert!(guard.is_held());
        assert_eq!(guard.idle_since(), None);
        assert_eq!(backend.counts(), (1, 0));

        // Additional active jobs do not re-acquire.
        guard.on_activity_changed(3, t0 + Duration::from_secs(5));
        assert!(guard.is_held());
        assert_eq!(backend.counts(), (1, 0));
    }

    #[test]
    fn stays_held_during_brief_idle_gap_under_timeout() {
        let backend = CountingBackend::default();
        let mut guard = TermuxWakeLock::with_backend(backend.clone());
        let t0 = base_instant();

        guard.on_activity_changed(1, t0);
        assert!(guard.is_held());

        // Transition to idle starts timer without releasing.
        let idle_start = t0 + Duration::from_secs(10);
        guard.on_activity_changed(0, idle_start);
        assert!(guard.is_held());
        assert_eq!(guard.idle_since(), Some(idle_start));
        assert_eq!(backend.counts(), (1, 0));

        // Still held at 119s idle.
        guard.on_activity_changed(0, idle_start + Duration::from_secs(119));
        assert!(guard.is_held());
        assert_eq!(backend.counts(), (1, 0));

        // New job before 120s clears idle timer without extra acquire/release.
        guard.on_activity_changed(1, idle_start + Duration::from_secs(119));
        assert!(guard.is_held());
        assert_eq!(guard.idle_since(), None);
        assert_eq!(backend.counts(), (1, 0));
    }

    #[test]
    fn releases_after_idle_timeout_and_reacquires_on_next_job() {
        let backend = CountingBackend::default();
        let mut guard = TermuxWakeLock::with_backend(backend.clone());
        let t0 = base_instant();

        guard.on_activity_changed(2, t0);
        let idle_start = t0 + Duration::from_secs(1);
        guard.on_activity_changed(0, idle_start);
        assert!(guard.is_held());

        // Exactly at IDLE_RELEASE_DURATION (120s), lock is released.
        let release_at = idle_start + IDLE_RELEASE_DURATION;
        guard.on_activity_changed(0, release_at);
        assert!(!guard.is_held());
        assert_eq!(guard.idle_since(), None);
        assert_eq!(backend.counts(), (1, 1));

        // Repeated idle notifications do not double-release.
        guard.on_activity_changed(0, release_at + Duration::from_secs(60));
        assert!(!guard.is_held());
        assert_eq!(backend.counts(), (1, 1));

        // Subsequent job re-acquires cleanly.
        guard.on_activity_changed(1, release_at + Duration::from_secs(90));
        assert!(guard.is_held());
        assert_eq!(backend.counts(), (2, 1));
    }

    #[test]
    fn releases_on_drop_only_when_held() {
        let held_backend = CountingBackend::default();
        {
            let mut guard = TermuxWakeLock::with_backend(held_backend.clone());
            guard.acquire();
            assert!(guard.is_held());
            assert_eq!(held_backend.counts(), (1, 0));
        }
        assert_eq!(held_backend.counts(), (1, 1));

        let idle_backend = CountingBackend::default();
        {
            let guard = TermuxWakeLock::with_backend(idle_backend.clone());
            assert!(!guard.is_held());
        }
        assert_eq!(idle_backend.counts(), (0, 0));

        let released_backend = CountingBackend::default();
        {
            let mut guard = TermuxWakeLock::with_backend(released_backend.clone());
            guard.acquire();
            guard.release();
            assert_eq!(released_backend.counts(), (1, 1));
        }
        assert_eq!(released_backend.counts(), (1, 1));
    }
}
