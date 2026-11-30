// SPDX-License-Identifier: MIT
//! The one transient-retry policy.
//!
//! [`Retry`] is a pure schedule (`min(base * 2^n, cap)`, or a clamped server
//! hint) plus an async driver, [`Retry::run`], that knows no transport: each
//! call site keeps its own per-attempt timeout, correlation handling and final
//! error. A site that must own its sleep (a shutdown `select!`) uses
//! [`Retry::delay`] alone.

use std::future::Future;
use std::time::Duration;

use reqwest::header::{HeaderMap, RETRY_AFTER};
use tokio::time::Instant;

/// Outcome of one attempt.
pub enum Step<T, E> {
    /// Finished, successfully or not; never retried.
    Done(Result<T, E>),
    /// Transient failure. `hint` is the server's wait (`Retry-After`), if any.
    Retry {
        /// The failure, returned if the retries stop here.
        err: E,
        /// The server's wait, if it named one.
        hint: Option<Duration>,
    },
}

/// Transient-retry schedule and stop rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retry {
    /// Wait before the first retry.
    pub base: Duration,
    /// Ceiling of the doubling schedule.
    pub cap: Duration,
    /// Retries after the first send; `None` retries until the deadline.
    pub max_retries: Option<u32>,
    /// Ceiling on a server-supplied hint.
    pub max_hint: Duration,
}

impl Retry {
    /// Wait before retry number `retry` (0-based): `min(base * 2^retry, cap)`.
    pub fn delay(&self, retry: u32) -> Duration {
        let mut delay = self.base;
        for _ in 0..retry {
            if delay.is_zero() || delay >= self.cap {
                break;
            }
            delay = delay.saturating_mul(2);
        }
        delay.min(self.cap)
    }

    /// The server hint, clamped to `max_hint`, else the scheduled delay.
    pub fn wait(&self, retry: u32, hint: Option<Duration>) -> Duration {
        hint.map_or_else(|| self.delay(retry), |h| h.min(self.max_hint))
    }

    /// Whether retry number `retry` would exceed `max_retries`.
    pub fn exhausted(&self, retry: u32) -> bool {
        self.max_retries.is_some_and(|max| retry >= max)
    }

    /// Run `op` until it is `Done`, retries run out, the monotonic `deadline`
    /// would be reached by the next wait, or `expired()` (a wall-clock guard)
    /// turns true. `op` gets the 0-based retry number. The first send is
    /// unconditional; a stop returns the last error.
    pub async fn run<T, E, F, Fut>(
        &self,
        deadline: Option<Instant>,
        expired: impl Fn() -> bool,
        op: F,
    ) -> Result<T, E>
    where
        F: FnMut(u32) -> Fut,
        Fut: Future<Output = Step<T, E>>,
    {
        self.run_noting(deadline, expired, |_, _, _| {}, op).await
    }

    /// [`Self::run`] that calls `on_wait(err, retry, delay)` once per wait it
    /// is about to take, so the caller logs it at its own level.
    pub async fn run_noting<T, E, F, Fut>(
        &self,
        deadline: Option<Instant>,
        expired: impl Fn() -> bool,
        on_wait: impl Fn(&E, u32, Duration),
        mut op: F,
    ) -> Result<T, E>
    where
        F: FnMut(u32) -> Fut,
        Fut: Future<Output = Step<T, E>>,
    {
        let past = |wait: Duration| {
            deadline.is_some_and(|d| d.saturating_duration_since(Instant::now()) <= wait)
                || expired()
        };
        let mut retry = 0u32;
        loop {
            match op(retry).await {
                Step::Done(result) => return result,
                Step::Retry { err, hint } => {
                    if self.exhausted(retry) {
                        return Err(err);
                    }
                    let delay = self.wait(retry, hint);
                    if past(delay) {
                        return Err(err);
                    }
                    on_wait(&err, retry, delay);
                    tokio::time::sleep(delay).await;
                    if past(Duration::ZERO) {
                        return Err(err);
                    }
                    retry += 1;
                }
            }
        }
    }
}

/// Numeric `Retry-After: <seconds>`; the HTTP-date form is not supported.
pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let secs = headers
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::client::COMPLETE_RETRY as UPLOAD;

    const BOUNDED: Retry = Retry {
        base: Duration::from_millis(250),
        cap: Duration::from_secs(4),
        max_retries: Some(5),
        max_hint: Duration::from_secs(30),
    };

    fn transient() -> crate::Error {
        crate::Error::Server("HTTP 503".into())
    }

    fn secs(r: &Retry, n: u32) -> Vec<f64> {
        (0..n).map(|i| r.delay(i).as_secs_f64()).collect()
    }

    #[test]
    fn delay_doubles_to_the_cap_and_saturates() {
        assert_eq!(secs(&UPLOAD, 7), [0.5, 1.0, 2.0, 4.0, 8.0, 10.0, 10.0]);
        assert_eq!(secs(&BOUNDED, 7), [0.25, 0.5, 1.0, 2.0, 4.0, 4.0, 4.0]);
        let stream = Retry {
            base: Duration::from_secs(1),
            cap: Duration::from_secs(30),
            max_retries: None,
            max_hint: Duration::from_secs(30),
        };
        assert_eq!(secs(&stream, 7), [1.0, 2.0, 4.0, 8.0, 16.0, 30.0, 30.0]);
        assert_eq!(UPLOAD.delay(u32::MAX), UPLOAD.cap);
        assert_eq!(UPLOAD.delay(32), UPLOAD.cap);
    }

    #[test]
    fn a_hint_replaces_the_schedule_and_is_clamped() {
        let secs = Duration::from_secs;
        assert_eq!(BOUNDED.wait(3, None), Duration::from_secs(2));
        assert_eq!(BOUNDED.wait(3, Some(secs(7))), secs(7));
        assert_eq!(BOUNDED.wait(0, Some(secs(3600))), secs(30));
    }

    #[test]
    fn retry_after_reads_whole_seconds_only() {
        let mut h = HeaderMap::new();
        assert_eq!(parse_retry_after(&h), None);
        h.insert(RETRY_AFTER, " 7 ".parse().unwrap());
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(7)));
        h.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2026 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&h), None);
    }

    #[tokio::test(start_paused = true)]
    async fn doubles_the_delay_to_the_cap_and_stops_before_the_deadline() {
        let start = Instant::now();
        let mut at = Vec::new();
        let result: crate::Result<()> = UPLOAD
            .run(
                Some(start + Duration::from_secs(40)),
                || false,
                |_| {
                    at.push(Instant::now() - start);
                    async {
                        Step::Retry {
                            err: transient(),
                            hint: None,
                        }
                    }
                },
            )
            .await;
        assert!(matches!(result, Err(crate::Error::Server(_))));
        let secs: Vec<f64> = at.iter().map(Duration::as_secs_f64).collect();
        assert_eq!(secs, [0.0, 0.5, 1.5, 3.5, 7.5, 15.5, 25.5, 35.5]);
    }

    #[tokio::test(start_paused = true)]
    async fn returns_a_finished_result_after_the_waits_it_needed() {
        let start = Instant::now();
        let result = UPLOAD
            .run(
                Some(start + Duration::from_mins(1)),
                || false,
                |n| async move {
                    if n < 2 {
                        Step::Retry {
                            err: transient(),
                            hint: None,
                        }
                    } else {
                        Step::Done(Ok(n + 1))
                    }
                },
            )
            .await;
        assert_eq!(result.unwrap(), 3);
        assert_eq!(Instant::now() - start, Duration::from_millis(1500));
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_retry_a_fatal_error() {
        let mut calls = 0;
        let result: crate::Result<()> = UPLOAD
            .run(
                Some(Instant::now() + Duration::from_mins(1)),
                || false,
                |_| {
                    calls += 1;
                    async { Step::Done(Err(crate::Error::Auth("no".into()))) }
                },
            )
            .await;
        assert!(matches!(result, Err(crate::Error::Auth(_))));
        assert_eq!(calls, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn stops_without_a_wait_when_the_wall_clock_has_already_expired() {
        let start = Instant::now();
        let mut calls = 0;
        let result: crate::Result<()> = UPLOAD
            .run(
                Some(start + Duration::from_mins(1)),
                || true,
                |_| {
                    calls += 1;
                    async {
                        Step::Retry {
                            err: transient(),
                            hint: None,
                        }
                    }
                },
            )
            .await;
        assert!(matches!(result, Err(crate::Error::Server(_))));
        assert_eq!(calls, 1);
        assert_eq!(Instant::now() - start, Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn sends_nothing_once_the_wall_clock_expires_during_the_wait() {
        let start = Instant::now();
        let mut calls = 0;
        let result: crate::Result<()> = UPLOAD
            .run(
                Some(start + Duration::from_mins(1)),
                || Instant::now() - start >= Duration::from_millis(500),
                |_| {
                    calls += 1;
                    async {
                        Step::Retry {
                            err: transient(),
                            hint: None,
                        }
                    }
                },
            )
            .await;
        assert!(matches!(result, Err(crate::Error::Server(_))));
        assert_eq!(calls, 1);
        assert_eq!(Instant::now() - start, Duration::from_millis(500));
    }

    #[tokio::test(start_paused = true)]
    async fn sends_nothing_after_a_late_wake_past_the_deadline() {
        let start = Instant::now();
        tokio::spawn(tokio::time::advance(Duration::from_mins(10)));
        let mut calls = 0;
        let result: crate::Result<()> = UPLOAD
            .run(
                Some(start + Duration::from_mins(1)),
                || false,
                |_| {
                    calls += 1;
                    async {
                        Step::Retry {
                            err: transient(),
                            hint: None,
                        }
                    }
                },
            )
            .await;
        assert!(matches!(result, Err(crate::Error::Server(_))));
        assert_eq!(calls, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn max_retries_gives_n_plus_one_sends_and_the_last_error() {
        let start = Instant::now();
        let mut calls = 0;
        let result: crate::Result<()> = BOUNDED
            .run(
                None,
                || false,
                |n| {
                    calls += 1;
                    async move {
                        Step::Retry {
                            err: crate::Error::Server(format!("send {n}")),
                            hint: None,
                        }
                    }
                },
            )
            .await;
        assert!(matches!(result, Err(crate::Error::Server(m)) if m == "send 5"));
        assert_eq!(calls, 6);
        assert_eq!(Instant::now() - start, Duration::from_millis(7750));
    }

    #[tokio::test(start_paused = true)]
    async fn a_hint_is_waited_clamped_and_still_bound_by_the_deadline() {
        let start = Instant::now();
        let hinted = |hint| {
            move |n: u32| async move {
                if n == 0 {
                    Step::Retry {
                        err: transient(),
                        hint: Some(hint),
                    }
                } else {
                    Step::Done(Ok(n))
                }
            }
        };
        BOUNDED
            .run(None, || false, hinted(Duration::from_secs(7)))
            .await
            .unwrap();
        assert_eq!(Instant::now() - start, Duration::from_secs(7));

        let start = Instant::now();
        BOUNDED
            .run(None, || false, hinted(Duration::from_hours(1)))
            .await
            .unwrap();
        assert_eq!(Instant::now() - start, Duration::from_secs(30));

        let start = Instant::now();
        let mut calls = 0;
        let result: crate::Result<u32> = BOUNDED
            .run(
                Some(start + Duration::from_secs(20)),
                || false,
                |n| {
                    calls += 1;
                    hinted(Duration::from_secs(25))(n)
                },
            )
            .await;
        assert!(result.is_err());
        assert_eq!(calls, 1);
        assert_eq!(Instant::now() - start, Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_that_ends_exactly_at_the_deadline_is_not_taken() {
        let start = Instant::now();
        let mut calls = 0;
        let result: crate::Result<()> = UPLOAD
            .run(
                Some(start + UPLOAD.base),
                || false,
                |_| {
                    calls += 1;
                    async {
                        Step::Retry {
                            err: transient(),
                            hint: None,
                        }
                    }
                },
            )
            .await;
        assert!(result.is_err());
        assert_eq!(calls, 1);
        assert_eq!(Instant::now() - start, Duration::ZERO);
    }

    #[test]
    fn delay_reaches_the_cap_after_more_than_31_doublings() {
        let slow = Retry {
            base: Duration::from_nanos(1),
            cap: Duration::from_secs(10),
            max_retries: None,
            max_hint: Duration::from_secs(10),
        };
        assert_eq!(slow.delay(30), Duration::from_nanos(1 << 30));
        assert_eq!(slow.delay(33), Duration::from_nanos(1 << 33));
        assert_eq!(slow.delay(34), Duration::from_secs(10));
        assert_eq!(slow.delay(60), Duration::from_secs(10));
        assert_eq!(slow.delay(u32::MAX), Duration::from_secs(10));
        let zero = Retry {
            base: Duration::ZERO,
            ..slow
        };
        assert_eq!(zero.delay(u32::MAX), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_huge_hint_and_ceiling_return_the_last_error_instead_of_panicking() {
        let huge = Retry {
            max_hint: Duration::MAX,
            ..BOUNDED
        };
        let start = Instant::now();
        let mut calls = 0;
        let result: crate::Result<()> = huge
            .run(
                Some(start + Duration::from_secs(1)),
                || false,
                |_| {
                    calls += 1;
                    async {
                        Step::Retry {
                            err: transient(),
                            hint: Some(Duration::MAX),
                        }
                    }
                },
            )
            .await;
        assert!(result.is_err());
        assert_eq!(calls, 1);
        assert_eq!(Instant::now() - start, Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn on_wait_is_called_once_per_wait_taken_and_never_for_a_stop() {
        let noted = std::cell::RefCell::new(Vec::new());
        let result: crate::Result<()> = BOUNDED
            .run_noting(
                None,
                || false,
                |_, retry, delay| noted.borrow_mut().push((retry, delay)),
                |_| async {
                    Step::Retry {
                        err: transient(),
                        hint: None,
                    }
                },
            )
            .await;
        assert!(result.is_err());
        let secs: Vec<(u32, u64)> = noted
            .borrow()
            .iter()
            .map(|(n, d)| (*n, d.as_millis() as u64))
            .collect();
        assert_eq!(secs, [(0, 250), (1, 500), (2, 1000), (3, 2000), (4, 4000)]);
    }
}
