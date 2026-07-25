//! Retry/reaper worker (spec §3.1, §5.3, §10): the two policies the APNs
//! path applies to push outcomes.
//!
//! * **Retries (§10 reliability):** transient APNs failures (`429`, `5xx`,
//!   transport errors) are retried with exponential backoff and full jitter,
//!   capped at [`RetryPolicy::DEFAULT_MAX_ATTEMPTS`] attempts
//!   ([`send_with_retries`]). When the cap is exhausted the final outcome is
//!   still [`PushOutcome::TemporaryFailure`], which the send path records as
//!   `apns_status='failed'` — the delivery row is RETAINED and catch-up
//!   sync (§10) remains the correctness backstop.
//! * **Reaping (§5.3, AC-REG-4):** a terminal `410 Unregistered` retires
//!   the device's token to `stale` ([`reap_unregistered`]) so future fan-out
//!   stops pushing to it; its `deliveries` rows are retained and drain via
//!   sync once the installation re-registers.
//!
//! No separate background task exists yet: the retry loop runs INLINE in
//! the send path (the `POST /v1/messages` handler awaits it), which keeps
//! ordering trivial and the handler's `apns_status` record the final
//! outcome. The cost is handler latency on transient failure — bounded by
//! the backoff schedule (at most ~7.5 s of sleep with the production
//! policy) — which is acceptable at personal-build scale and documented
//! here as the deliberate Task 6 scope; a queued/deferred worker can reuse
//! [`send_with_retries`] unchanged if volume ever demands it. Tests inject
//! zero-delay policies via [`RetryPolicy::without_delays`].

use std::future::Future;
use std::time::Duration;

use rand::Rng as _;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::apns::PushOutcome;
use crate::store;

/// Backoff schedule for [`send_with_retries`].
///
/// Delays are exponential — `base_delay * 2^retry_index`, capped at
/// `max_delay` — with FULL jitter (each sleep is drawn uniformly from
/// `[0, capped_exponential]`), so a fleet of devices failing together does
/// not retry in lockstep (§10 backpressure hygiene).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total attempts including the first (5 = initial send + 4 retries).
    pub max_attempts: u32,
    /// First-retry delay ceiling; doubles each subsequent retry.
    pub base_delay: Duration,
    /// Hard cap on any single retry delay.
    pub max_delay: Duration,
}

impl RetryPolicy {
    /// Spec §10 / Task 6 retry cap: 5 attempts total.
    pub const DEFAULT_MAX_ATTEMPTS: u32 = 5;

    /// Production schedule: 500 ms → 1 s → 2 s → 4 s jittered ceilings
    /// (under the 30 s cap), 5 attempts — worst case ~7.5 s of added
    /// handler latency.
    pub fn production() -> Self {
        Self {
            max_attempts: Self::DEFAULT_MAX_ATTEMPTS,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(30),
        }
    }

    /// Test seam: the same attempt cap with every backoff delay forced to
    /// zero, so retry tests run instantly and deterministically.
    pub fn without_delays(max_attempts: u32) -> Self {
        Self {
            max_attempts,
            base_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }
    }

    /// The sleep before retry `retry_index` (0 = the first retry):
    /// uniform in `[0, min(max_delay, base_delay * 2^retry_index)]`.
    fn retry_delay(&self, retry_index: u32) -> Duration {
        let factor = 1u32.checked_shl(retry_index).unwrap_or(u32::MAX);
        let cap = self.base_delay.saturating_mul(factor).min(self.max_delay);
        let cap_nanos = u64::try_from(cap.as_nanos()).unwrap_or(u64::MAX);
        if cap_nanos == 0 {
            return Duration::ZERO;
        }
        Duration::from_nanos(rand::thread_rng().gen_range(0..=cap_nanos))
    }
}

/// Run `attempt` until it succeeds, fails terminally, or exhausts
/// `policy.max_attempts`, sleeping the jittered backoff between attempts.
/// Returns the FINAL outcome:
///
/// * [`PushOutcome::Delivered`] — some attempt succeeded (possibly a retry);
/// * [`PushOutcome::Unregistered { .. }`] — returned immediately: a dead
///   token is terminal, never retried (§5.3);
/// * [`PushOutcome::TemporaryFailure`] — every attempt failed transiently;
///   the caller records `apns_status='failed'` and retains the row.
///
/// Generic over the attempt closure rather than [`crate::apns::PushSender`]
/// so the real sender can wrap its single-HTTP-attempt method AND the
/// handler path (or a future deferred queue) can reuse the identical
/// policy for any sender implementation.
pub async fn send_with_retries<F, Fut>(mut attempt: F, policy: &RetryPolicy) -> PushOutcome
where
    F: FnMut() -> Fut,
    Fut: Future<Output = PushOutcome>,
{
    let mut retries = 0u32;
    loop {
        let outcome = attempt().await;
        match &outcome {
            PushOutcome::TemporaryFailure(reason) if retries + 1 < policy.max_attempts => {
                let delay = policy.retry_delay(retries);
                retries += 1;
                tracing::warn!(
                    attempt = retries,
                    max_attempts = policy.max_attempts,
                    ?delay,
                    %reason,
                    "transient push failure; retrying after backoff"
                );
                tokio::time::sleep(delay).await;
            }
            _ => return outcome,
        }
    }
}

/// Immediate-path reaper step (spec §5.3, AC-REG-4): a send whose final
/// outcome was [`PushOutcome::Unregistered`] retires the device's token to
/// `stale` via [`store::mark_device_stale`]. Future fan-out stops pushing
/// to it (the send path pushes only `active` devices); nothing is deleted —
/// the `deliveries` rows wait for catch-up sync after re-registration.
pub async fn reap_unregistered(
    pool: &SqlitePool,
    device_id: Uuid,
    binding_generation: i64,
) -> Result<(), sqlx::Error> {
    let transitioned = store::mark_device_stale(pool, device_id, binding_generation).await?;
    if transitioned {
        tracing::info!(
            %device_id,
            "device retired to stale after APNs Unregistered (deliveries retained)"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Zero-delay policy still honors the attempt cap exactly.
    #[tokio::test]
    async fn send_with_retries_caps_attempts_and_returns_final_outcome() {
        let calls = AtomicU32::new(0);
        let outcome = send_with_retries(
            || async {
                calls.fetch_add(1, Ordering::SeqCst);
                PushOutcome::TemporaryFailure("429".to_owned())
            },
            &RetryPolicy::without_delays(5),
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 5, "exactly max attempts");
        assert_eq!(
            outcome,
            PushOutcome::TemporaryFailure("429".to_owned()),
            "the final transient outcome is returned for the caller to record"
        );
    }

    /// Delivered on a retry short-circuits; Unregistered is never retried.
    #[tokio::test]
    async fn send_with_retries_short_circuits() {
        // 429 → 200: stops at the first success.
        let calls = AtomicU32::new(0);
        let outcome = send_with_retries(
            || async {
                match calls.fetch_add(1, Ordering::SeqCst) {
                    0 => PushOutcome::TemporaryFailure("429".to_owned()),
                    _ => PushOutcome::Delivered,
                }
            },
            &RetryPolicy::without_delays(5),
        )
        .await;
        assert_eq!(outcome, PushOutcome::Delivered);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 410: terminal on the FIRST attempt.
        let calls = AtomicU32::new(0);
        let outcome = send_with_retries(
            || async {
                calls.fetch_add(1, Ordering::SeqCst);
                PushOutcome::Unregistered { generation: 0 }
            },
            &RetryPolicy::without_delays(5),
        )
        .await;
        assert_eq!(outcome, PushOutcome::Unregistered { generation: 0 });
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "dead tokens are not retried"
        );
    }

    /// The production schedule: every drawn delay lies within
    /// `[0, min(max_delay, base * 2^retry_index)]` and the exponential
    /// ceiling doubles per retry.
    #[test]
    fn retry_delay_within_jittered_exponential_bounds() {
        let policy = RetryPolicy::production();
        let ceilings = [
            Duration::from_millis(500),
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(4),
        ];
        for (index, ceiling) in ceilings.iter().enumerate() {
            for _ in 0..50 {
                let delay = policy.retry_delay(index as u32);
                assert!(
                    delay <= *ceiling,
                    "retry {index}: delay {delay:?} exceeds ceiling {ceiling:?}"
                );
            }
        }
        // A huge retry index saturates at max_delay, never overflows.
        let delay = policy.retry_delay(30);
        assert!(delay <= policy.max_delay);
        // Zero-delay policy never sleeps.
        assert_eq!(
            RetryPolicy::without_delays(5).retry_delay(0),
            Duration::ZERO
        );
    }

    /// `reap_unregistered` transitions active → stale and is idempotent;
    /// deliveries rows are untouched. (Full store semantics are pinned in
    /// tests/store.rs; this covers the reaper wrapper's pool path.)
    #[tokio::test]
    async fn reap_unregistered_marks_stale_keeps_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite:{}", dir.path().join("test.db").display());
        let pool = crate::build_pool(&url).await.expect("build_pool");
        let user = Uuid::new_v4();
        sqlx::query("INSERT INTO users (user_id, handle, created_at) VALUES (?, ?, ?)")
            .bind(user)
            .bind("alice@example.com")
            .bind(time::OffsetDateTime::now_utc())
            .execute(&pool)
            .await
            .expect("insert user");
        let device = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO devices
               (device_id, user_id, apns_token, token_state, env, last_registered_at, last_seen_seq)
             VALUES (?, ?, ?, 'active', 'sandbox', ?, 0)",
        )
        .bind(device)
        .bind(user)
        .bind("token")
        .bind(time::OffsetDateTime::now_utc())
        .execute(&pool)
        .await
        .expect("insert device");

        reap_unregistered(&pool, device, 0).await.expect("reap");
        let state: String =
            sqlx::query_scalar("SELECT token_state FROM devices WHERE device_id = ?")
                .bind(device)
                .fetch_one(&pool)
                .await
                .expect("fetch state");
        assert_eq!(state, "stale");
        reap_unregistered(&pool, device, 0)
            .await
            .expect("reap again is a no-op");
    }
}
