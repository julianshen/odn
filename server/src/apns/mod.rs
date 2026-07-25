//! Push abstraction (spec §6 step 4, §7): the seam between the durable
//! send path and APNs.
//!
//! The `POST /v1/messages` handler persists the message and its delivery
//! rows FIRST (the §4.1 invariant) and only then calls [`PushSender`] once
//! per active-token delivery. The real HTTP/2 sender is
//! [`sender::ApnsPushSender`]; [`FakePushSender`] is restricted to explicit
//! dev/test wiring. ES256 provider-token authentication (the
//! `authorization: bearer <jwt>` of spec §7.1) lives in [`auth`] (Task 5).

pub mod auth;
pub mod payload;
pub mod sender;

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use uuid::Uuid;

use crate::store::{Delivery, Message};

/// Bounds for all production APNs requests. The total timeout includes
/// connection establishment, response headers, and response body reads.
pub const APNS_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
pub const APNS_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// §7.2 APNs hosts.
pub const DEFAULT_SANDBOX_BASE_URL: &str = "https://api.sandbox.push.apple.com";
pub const DEFAULT_PRODUCTION_BASE_URL: &str = "https://api.push.apple.com";

/// Build the bounded HTTP client shared by APNs validation, delivery, and the
/// manual smoke binary. The total timeout covers connection establishment,
/// response headers, and response body reads.
pub fn build_client() -> Result<reqwest::Client, reqwest::Error> {
    build_client_with_timeouts(APNS_CONNECT_TIMEOUT, APNS_REQUEST_TIMEOUT)
}

fn build_client_with_timeouts(
    connect_timeout: Duration,
    request_timeout: Duration,
) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .build()
}

/// Shared APNs configuration and resources. Keeping this behind one `Arc`
/// ensures sender and validator reuse the parsed key, JWT cache, connection
/// pool, topic, and environment routing configuration.
pub struct ApnsProvider {
    auth: Arc<auth::ApnsAuth>,
    client: reqwest::Client,
    topic: String,
    sandbox_base_url: String,
    production_base_url: String,
}

impl ApnsProvider {
    pub fn new(
        auth: Arc<auth::ApnsAuth>,
        client: reqwest::Client,
        topic: impl Into<String>,
        sandbox_base_url: impl Into<String>,
        production_base_url: impl Into<String>,
    ) -> Self {
        Self {
            auth,
            client,
            topic: topic.into(),
            sandbox_base_url: sandbox_base_url.into().trim_end_matches('/').to_owned(),
            production_base_url: production_base_url.into().trim_end_matches('/').to_owned(),
        }
    }

    pub fn with_defaults(
        auth: Arc<auth::ApnsAuth>,
        client: reqwest::Client,
        topic: impl Into<String>,
    ) -> Self {
        Self::new(
            auth,
            client,
            topic,
            DEFAULT_SANDBOX_BASE_URL,
            DEFAULT_PRODUCTION_BASE_URL,
        )
    }

    pub fn auth(&self) -> &Arc<auth::ApnsAuth> {
        &self.auth
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn topic(&self) -> &str {
        &self.topic
    }

    pub fn base_url_for(&self, env: crate::store::DeviceEnv) -> &str {
        match env {
            crate::store::DeviceEnv::Sandbox => &self.sandbox_base_url,
            crate::store::DeviceEnv::Production => &self.production_base_url,
        }
    }
}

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
/// [`PushOutcome::Delivered`]. (The Task 4 sketch showed `(String, i64)`;
/// `message_id` is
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bounded_client_times_out_a_stalled_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stalled server");
        let address = listener.local_addr().expect("stalled server address");
        tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.expect("accept request");
            std::future::pending::<()>().await;
        });

        let client = build_client_with_timeouts(Duration::from_secs(1), Duration::from_millis(50))
            .expect("build test client");
        let error = client
            .get(format!("http://{address}"))
            .send()
            .await
            .expect_err("stalled request must hit the total timeout");
        assert!(error.is_timeout(), "expected timeout error, got {error}");
    }
}
