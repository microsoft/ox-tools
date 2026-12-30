// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use tick::Clock;
use tokio::sync::{Notify, Semaphore};

/// Limits concurrency and supports temporary pausing of work dispatch.
///
/// Wrap in an `Arc` via [`Throttler::new`], then call [`Throttler::acquire`] before
/// each unit of work. At most `max_concurrent` tasks will run simultaneously.
/// Any task can call [`Throttler::pause_for`] to temporarily halt new work dispatch
/// (e.g. in response to downstream backpressure).
///
/// When multiple tasks call [`Throttler::pause_for`] concurrently, the longest
/// pause wins — shorter pauses are ignored if a longer one is already active.
#[derive(Debug)]
pub struct Throttler {
    semaphore: Arc<Semaphore>,
    paused: AtomicBool,
    resume: Notify,
    // Lazy initialization keeps construction and unpaused acquisition independent of Tokio.
    clock: OnceLock<Clock>,
    /// Tracks when the current pause should expire. Used to ensure the longest
    /// pause wins when multiple `pause_for` calls overlap.
    resume_at: std::sync::Mutex<Option<Instant>>,
}

impl Throttler {
    /// Create a new throttler that allows at most `max_concurrent` tasks at a time.
    // #[gamma::skip(parameter.default_shadow, tag = "timeout", reason = "a zero-capacity semaphore can never issue a work permit")]
    pub fn new(max_concurrent: usize) -> Arc<Self> {
        Arc::new(Self {
            // #[gamma::skip(expr.decrement, tag = "timeout", reason = "the campaign reduced a one-slot throttler to zero slots, so acquisition can never complete")]
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
            // #[gamma::skip(literal.bool_flip, tag = "timeout", reason = "a throttler initialized as paused has no task scheduled to resume it")]
            paused: AtomicBool::new(false),
            resume: Notify::new(),
            clock: OnceLock::new(),
            resume_at: std::sync::Mutex::new(None),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_clock(max_concurrent: usize, clock: Clock) -> Arc<Self> {
        let throttler = Self::new(max_concurrent);
        throttler
            .clock
            .set(clock)
            .expect("a newly constructed throttler has not initialized its clock");
        throttler
    }

    /// Wait until unpaused, then acquire a concurrency slot.
    ///
    /// The returned permit must be held for the duration of the work. When it
    /// is dropped, the slot becomes available for another task.
    pub async fn acquire(&self) -> tokio::sync::OwnedSemaphorePermit {
        loop {
            // Register the notification future *before* checking the condition to avoid
            // lost wakeups. `Notify::notified()` only enrolls in the waiter list when the
            // future is first polled, so it must be pinned and enabled explicitly:
            // otherwise a `notify_waiters` that lands between the check and the first poll
            // is dropped, and this task parks until the next pause cycle.
            let notified = self.resume.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();

            // #[gamma::skip(cond.always_true, cond.negate, tag = "timeout", reason = "waiting while the throttler is unpaused has no notification that can wake the task")]
            // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "the second paused check rejects the acquired permit; removing this fast-path only changes a parked waiter into a transient acquire-and-release loop")]
            if self.paused.load(Ordering::Acquire) {
                notified.await;
                // #[gamma::skip(loop.delete_continue, tag = "equivalent", reason = "after notification the following permit acquisition and second paused check produce the same externally observable result")]
                continue;
            }

            let permit = Arc::clone(&self.semaphore)
                .acquire_owned()
                .await
                .expect("semaphore is never closed");

            // Double-check: if a pause started while we were waiting for the
            // semaphore, release the permit and wait for the pause to lift.
            // #[gamma::skip(cond.always_true, cond.negate, tag = "timeout", reason = "rejecting every permit makes acquisition loop forever")]
            if self.paused.load(Ordering::Acquire) {
                drop(permit);
                continue;
            }

            return permit;
        }
    }

    /// Returns whether the throttler is currently paused.
    // #[gamma::skip(fn_value.bool_true, tag = "timeout", reason = "the campaign forced permanent paused status and retrying callers never finished")]
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Minimum extension required for a new pause to override an active one.
    /// Prevents near-simultaneous callers (e.g. concurrent tasks that all
    /// discovered the same rate-limit reset time) from each "winning" the pause
    /// due to tiny `Instant::now()` drift between calls.
    const MIN_PAUSE_EXTENSION: Duration = Duration::from_secs(1);

    /// Pause dispatching for `duration`, then automatically resume.
    ///
    /// Tasks already running are not interrupted. Tasks waiting in [`acquire`](Self::acquire)
    /// will remain parked until the duration elapses. If a pause with a similar
    /// or longer duration is already active, this call is a no-op and returns `false`.
    /// Returns `true` only when a new pause is actually established.
    pub fn pause_for(self: &Arc<Self>, duration: Duration) -> bool {
        let Some(resume) = self.prepare_pause(duration) else {
            return false;
        };
        drop(tokio::spawn(resume));
        true
    }

    /// Installs a pause synchronously on `Some`; the caller must drive the returned future
    /// to resume dispatch and notify waiters.
    #[expect(clippy::significant_drop_tightening, reason = "paused must be set inside the lock for correctness")]
    pub(crate) fn prepare_pause(self: &Arc<Self>, duration: Duration) -> Option<impl Future<Output = ()> + use<>> {
        let clock = self.clock.get_or_init(Clock::new_tokio);
        let new_resume_at = clock.instant() + duration;

        {
            let mut guard = self.resume_at.lock().expect("lock not poisoned");
            if guard.is_some_and(|existing| pause_is_equivalent_or_longer(existing, new_resume_at)) {
                return None;
            }
            *guard = Some(new_resume_at);
            // Set paused inside the lock so that resume_at and paused are always
            // consistent when observed together.
            self.paused.store(true, Ordering::Release);
        }
        let this = Arc::clone(self);
        let delay = clock.delay(duration);
        Some(async move {
            delay.await;

            // #[gamma::skip(cond.always_false, cond.always_true, cond.negate, tag = "timeout", reason = "the resume condition must both clear paused state and notify only for the current pause")]
            if Self::try_resume(&this) {
                // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "tasks parked for a pause require notification after paused state is cleared")]
                this.resume.notify_waiters();
            }
        })
    }

    /// Attempt to resume after a pause expires. Returns `true` if the pause was
    /// lifted, `false` if a longer pause was scheduled after us.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "paused must be cleared inside the lock for correctness"
    )]
    fn try_resume(this: &Arc<Self>) -> bool {
        let mut guard = this.resume_at.lock().expect("lock not poisoned");
        if guard.is_some_and(|t| pause_has_expired(this.clock.get_or_init(Clock::new_tokio).instant(), t)) {
            *guard = None;
            // Clear paused inside the lock so that resume_at and paused
            // are always consistent when observed together.
            this.paused.store(false, Ordering::Release);
            true
        } else {
            false
        }
    }
}

fn pause_is_equivalent_or_longer(existing: Instant, new_resume_at: Instant) -> bool {
    existing + Throttler::MIN_PAUSE_EXTENSION >= new_resume_at
}

fn pause_has_expired(now: Instant, resume_at: Instant) -> bool {
    now >= resume_at
}

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use core::sync::atomic::AtomicUsize;

    use tick::ClockControl;

    use super::*;

    async fn acquire_with_timeout(throttler: &Arc<Throttler>, timeout: Duration) -> tokio::sync::OwnedSemaphorePermit {
        tokio::time::timeout(timeout, throttler.acquire())
            .await
            .expect("acquire should complete before the test timeout")
    }

    #[test]
    fn construction_and_unpaused_acquisition_do_not_need_a_runtime() {
        let throttler = Throttler::new(1);
        let mut acquire = std::pin::pin!(throttler.acquire());
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let std::task::Poll::Ready(_permit) = acquire.as_mut().poll(&mut context) else {
            panic!("an unpaused concurrency slot must be available without a runtime");
        };
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot call CreateIoCompletionPort on Windows")]
    async fn limits_concurrency() {
        let throttler = Throttler::new(2);
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));

        let tasks: Vec<_> = (0..10)
            .map(|_| {
                let throttler = Arc::clone(&throttler);
                let active = Arc::clone(&active);
                let max_seen = Arc::clone(&max_seen);
                tokio::spawn(async move {
                    let _permit = throttler.acquire().await;
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    _ = max_seen.fetch_max(current, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    _ = active.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();

        tokio::time::timeout(Duration::from_secs(2), futures_util::future::join_all(tasks))
            .await
            .expect("all workers should complete before the test timeout");

        assert!(max_seen.load(Ordering::SeqCst) <= 2);
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot call CreateIoCompletionPort on Windows")]
    async fn pause_blocks_new_work() {
        let throttler = Throttler::new(5);

        // Pause for 200ms
        let _ = throttler.pause_for(Duration::from_millis(200));

        let start = tokio::time::Instant::now();
        let _permit = acquire_with_timeout(&throttler, Duration::from_secs(2)).await;
        let elapsed = start.elapsed();

        // Should have waited at least ~200ms
        assert!(elapsed >= Duration::from_millis(150));
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot call CreateIoCompletionPort on Windows")]
    async fn acquire_unblocks_after_short_pause() {
        // Verifies that acquire() does not deadlock when a pause lifts
        // (the register-before-check Notify pattern prevents lost wakeups).
        let throttler = Throttler::new(1);

        let _ = throttler.pause_for(Duration::from_millis(50));

        let start = tokio::time::Instant::now();
        let _permit = acquire_with_timeout(&throttler, Duration::from_secs(2)).await;
        let elapsed = start.elapsed();

        // Must have waited for the pause, but not much longer
        assert!(elapsed >= Duration::from_millis(30));
        assert!(elapsed < Duration::from_secs(2), "acquire() should not deadlock");
    }

    #[tokio::test]
    async fn no_work_dispatched_during_pause() {
        let control = ClockControl::new();
        let throttler = Throttler::with_clock(5, control.to_clock());
        let resume = throttler
            .prepare_pause(Duration::from_millis(200))
            .expect("no existing pause can prevent the first pause");
        let mut resume = std::pin::pin!(resume);
        let mut acquire = std::pin::pin!(throttler.acquire());

        assert!(futures_util::poll!(&mut resume).is_pending());
        assert!(futures_util::poll!(&mut acquire).is_pending());
        control.advance(Duration::from_millis(199));
        assert!(futures_util::poll!(&mut resume).is_pending());
        assert!(futures_util::poll!(&mut acquire).is_pending());
        control.advance(Duration::from_millis(1));
        assert!(futures_util::poll!(&mut resume).is_ready());
        let std::task::Poll::Ready(_permit) = futures_util::poll!(&mut acquire) else {
            panic!("acquisition must become ready at the pause deadline");
        };
        assert!(!throttler.is_paused());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot call CreateIoCompletionPort on Windows")]
    async fn longer_pause_wins() {
        let throttler = Throttler::new(5);

        // First pause: 100ms
        assert!(throttler.pause_for(Duration::from_millis(100)));
        // Second pause: 2000ms — must exceed first + MIN_PAUSE_EXTENSION (1s)
        assert!(throttler.pause_for(Duration::from_secs(2)));

        let start = tokio::time::Instant::now();
        let _permit = acquire_with_timeout(&throttler, Duration::from_secs(4)).await;
        let elapsed = start.elapsed();

        // Should wait for the longer pause
        assert!(elapsed >= Duration::from_millis(1500));
    }

    /// A pause that is lifted between the paused-flag check and the first poll of the
    /// notification future must still wake the waiter. `notify_waiters` leaves no permit
    /// behind, so an unregistered waiter would park until some later pause happened to
    /// notify again.
    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot call CreateIoCompletionPort on Windows")]
    async fn acquire_wakes_when_pause_is_lifted() {
        for _ in 0..50 {
            let throttler = Throttler::new(1);
            let _ = throttler.pause_for(Duration::from_millis(20));

            let waiter = {
                let throttler = Arc::clone(&throttler);
                tokio::spawn(async move {
                    let _permit = throttler.acquire().await;
                })
            };

            tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .expect("acquire must resume once the pause is lifted")
                .expect("waiter task must not panic");
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot call CreateIoCompletionPort on Windows")]
    async fn is_paused_reflects_the_current_state() {
        let throttler = Throttler::new(1);
        assert!(!throttler.is_paused());

        assert!(throttler.pause_for(Duration::from_millis(100)));
        assert!(throttler.is_paused());

        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(!throttler.is_paused());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires tokio timers")]
    async fn pause_resume_state_machine_is_bounded() {
        let throttler = Throttler::new(1);
        assert!(!throttler.is_paused());

        {
            let mut guard = throttler.resume_at.lock().expect("lock not poisoned");
            *guard = Some(Instant::now() + Duration::from_mins(1));
            throttler.paused.store(true, Ordering::Release);
        }

        assert!(throttler.is_paused());
        assert!(!Throttler::try_resume(&throttler), "a pause must not resume before its deadline");
        assert!(throttler.is_paused());

        {
            let mut guard = throttler.resume_at.lock().expect("lock not poisoned");
            *guard = Some(Instant::now());
        }
        assert!(Throttler::try_resume(&throttler), "an expired pause must resume immediately");

        assert!(!throttler.is_paused());
        assert!(
            throttler.resume_at.lock().expect("lock not poisoned").is_none(),
            "resuming must clear the expired deadline"
        );
        let _permit = tokio::time::timeout(Duration::from_millis(100), throttler.acquire())
            .await
            .expect("work must acquire promptly after a pause resumes");
    }

    #[test]
    fn pause_deadline_comparisons_include_the_exact_boundary() {
        let now = Instant::now();

        assert!(pause_is_equivalent_or_longer(now, now + Throttler::MIN_PAUSE_EXTENSION));
        assert!(!pause_is_equivalent_or_longer(
            now,
            now + Throttler::MIN_PAUSE_EXTENSION + Duration::from_nanos(1)
        ));
        assert!(pause_has_expired(now, now));
        assert!(!pause_has_expired(now, now + Duration::from_nanos(1)));
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot call CreateIoCompletionPort on Windows")]
    async fn a_shorter_pause_does_not_override_a_longer_one() {
        let throttler = Throttler::new(1);

        assert!(throttler.pause_for(Duration::from_secs(30)));
        assert!(!throttler.pause_for(Duration::from_millis(50)), "a shorter pause must be ignored");
        assert!(throttler.is_paused());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot call CreateIoCompletionPort on Windows")]
    async fn a_similar_extension_within_the_minimum_extension_is_ignored() {
        let throttler = Throttler::new(1);

        assert!(throttler.pause_for(Duration::from_secs(30)));
        assert!(
            !throttler.pause_for(Duration::from_millis(30_500)),
            "a pause that extends the deadline by less than the minimum extension must be ignored"
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot call CreateIoCompletionPort on Windows")]
    async fn a_permit_acquired_during_a_pause_is_released_again() {
        let throttler = Throttler::new(1);

        // Occupy the only slot so the spawned task parks inside `acquire` on the semaphore.
        let permit = throttler.acquire().await;

        let waiter_throttler = Arc::clone(&throttler);
        let waiter = tokio::spawn(async move {
            let start = tokio::time::Instant::now();
            let _permit = waiter_throttler.acquire().await;
            start.elapsed()
        });

        tokio::time::sleep(Duration::from_millis(50)).await;

        // Pause, then hand the slot over: the waiter wakes up holding a permit while the
        // throttler is paused, and must give it back and wait for the pause to lift.
        assert!(throttler.pause_for(Duration::from_millis(300)));
        drop(permit);

        let elapsed = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter should complete after the pause")
            .expect("waiter task must not panic");
        assert!(
            elapsed >= Duration::from_millis(250),
            "permit was handed out during the pause: {elapsed:?}"
        );
    }
}
