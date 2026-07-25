//! Push abstraction (spec §6 step 4, §7): the seam between the durable
//! send path and APNs.
//!
//! The `POST /v1/messages` handler persists the message and its delivery
//! rows FIRST (the §4.1 invariant) and only then calls [`PushSender`] once
//! per active-token delivery — so the entire send path is testable before a
//! real APNs connection exists (PRD Risk #1 mitigation). The real HTTP/2
//! sender is [`sender::ApnsPushSender`] (Task 6); [`FakePushSender`] is the
//! dev/test fallback wired in `main.rs` when no Apple assets are
//! configured. ES256 provider-token authentication (the
//! `authorization: bearer <jwt>` of spec §7.1) lives in [`auth`] (Task 5).

pub mod auth;
pub mod payload;
pub mod sender;

use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use uuid::Uuid;

use crate::store::{Delivery, Message};

/// Verdict of a single [`PushSender::send`] attempt for one delivery row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome {
    /// APNs accepted the push (`200`).
    Delivered,
    /// Transient failure (e.g. `429`/`5xx`): worth retrying later; the
    /// delivery row must be retained (AC-DEL-2) — catch-up sync is the
    /// correctness backstop regardless.
    TemporaryFailure(String),
    /// APNs reported the token dead (`410 Unregistered`): the delivery row
    /// is retained (AC-REG-4) and the Task 6 reaper
    /// ([`crate::worker::reaper::reap_unregistered`]) marks the device
    /// `stale`.
    Unregistered,
}

/// Sends one persisted delivery to its device via APNs.
///
/// Why not `async fn` in the trait: a native `async fn` desugars to
/// `-> impl Future`, which is not dyn-compatible, and `AppState` stores the
/// sender as `Arc<dyn PushSender>`. This signature is exactly the
/// desugaring `#[async_trait]` would produce — an explicit boxed future —
/// chosen so the crate takes no extra dependency. Implementors write
/// `Box::pin(async move { ... })`.
pub trait PushSender: Send + Sync {
    fn send<'a>(
        &'a self,
        delivery: &'a Delivery,
        message: &'a Message,
    ) -> Pin<Box<dyn Future<Output = PushOutcome> + Send + 'a>>;
}

/// Test/dev [`PushSender`]: records every invocation as
/// `(message_id, seq)` — the delivery's coordinates, so tests can prove the
/// pushed seq values were committed in `deliveries` BEFORE the push was
/// attempted (AC-4.1 persist-before-push) — and always reports
/// [`PushOutcome::Delivered`]. Wired in `main.rs` until Task 6 ships the
/// real sender. (The Task 4 sketch showed `(String, i64)`; `message_id` is
/// a [`Uuid`] in the store types, so the record is `(Uuid, i64)`.)
#[derive(Debug, Default)]
pub struct FakePushSender {
    /// Invocations in call order: `(message_id, seq)` per `send`.
    pub sent: Mutex<Vec<(Uuid, i64)>>,
}

impl PushSender for FakePushSender {
    fn send<'a>(
        &'a self,
        delivery: &'a Delivery,
        _message: &'a Message,
    ) -> Pin<Box<dyn Future<Output = PushOutcome> + Send + 'a>> {
        Box::pin(async move {
            self.sent
                .lock()
                .expect("FakePushSender.sent mutex poisoned")
                .push((delivery.message_id, delivery.seq));
            PushOutcome::Delivered
        })
    }
}
