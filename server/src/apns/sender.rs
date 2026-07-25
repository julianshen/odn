//! The real APNs sender (spec §7.2–7.5, Task 6): [`ApnsPushSender`]
//! translates a persisted delivery into ONE HTTP/2 APNs request.
//!
//! Per attempt (spec §7.3):
//!
//! 1. Resolve the push target from the store: the recipient device's
//!    `apns_token` + `env` (fixed at registration, §5.1) and the sender's
//!    handle (for the §7.5 `m.sender_handle` / alert title).
//! 2. Route to the environment's host (§7.2, AC-SEC-4): `sandbox` →
//!    `api.sandbox.push.apple.com`, `production` → `api.push.apple.com`.
//! 3. `POST /3/device/<token>` with the Task 5 provider JWT, the §7.3
//!    headers, and the §7.5 hybrid payload ([`crate::apns::payload`]).
//! 4. Map the response: `200` → [`PushOutcome::Delivered`]; `400`/`404`/
//!    `410` with reason `Unregistered`/`BadDeviceToken` →
//!    [`PushOutcome::Unregistered`]; everything else — `429`, `5xx`,
//!    transport errors — → [`PushOutcome::TemporaryFailure`].
//!
//! [`send`](PushSender::send) is deliberately a SINGLE attempt: the retry
//! policy (backoff on `TemporaryFailure`) and dead-token reaping (mark the
//! device `stale` on `Unregistered`) live one layer up, applied inline by
//! the send path via [`crate::worker::reaper`] — so every [`PushSender`]
//! implementation, real or fake, gets identical policy treatment.
//!
//! The HTTP client is one long-lived `reqwest::Client` held for the
//! process lifetime: its built-in pool reuses HTTP/2 connections across
//! sends (§7.2 "the sender maintains a pool and reuses connections").
//!
//! **Test seam:** [`ApnsPushSender::with_parts`] injects the client and
//! both base URLs. Integration tests point both environments at a local
//! stub over cleartext HTTP/1.1 (a plain `reqwest::Client::new()` speaks
//! HTTP/1.1 to `http://` URLs and h2 to APNs via ALPN — no special build
//! is needed on either side).

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::Value;
use sqlx::SqlitePool;
use time::OffsetDateTime;

use super::auth::ApnsAuth;
use super::payload;
use super::{ApnsProvider, PushOutcome, PushSender, build_client};
use crate::store::{Delivery, DeviceEnv, Message};

/// Environment variable holding the app's bundle id (§7.3 `apns-topic`).
pub const ENV_TOPIC: &str = "APNS_TOPIC";

/// §7.2 hosts.
pub const DEFAULT_SANDBOX_BASE_URL: &str = "https://api.sandbox.push.apple.com";
pub const DEFAULT_PRODUCTION_BASE_URL: &str = "https://api.push.apple.com";

/// `apns-expiration` horizon: every alert push is stored-and-forwarded by
/// APNs until this long after send (§7.3 "set to a real deadline"). 24 h is
/// deliberately SHORTER than §7.3's 28-day example: the durable log plus
/// catch-up sync is the correctness channel (§10), so a long APNs-side
/// horizon only risks a device that returns after days being buried under
/// stale alerts; 24 h covers the realistic offline window (overnight, a
/// flight, a dead battery) and nothing more.
pub const PUSH_EXPIRATION: Duration = Duration::from_secs(24 * 60 * 60);

/// Production [`PushSender`] over the APNs HTTP/2 API. Construct via
/// [`ApnsPushSender::new`] (or [`ApnsPushSender::with_parts`] in tests) and
/// share as `Arc<dyn PushSender>`.
pub struct ApnsPushSender {
    /// Shared authentication and pooled client for the process lifetime.
    provider: std::sync::Arc<ApnsProvider>,
    pool: SqlitePool,
    topic: String,
    sandbox_base_url: String,
    production_base_url: String,
}

/// The per-send target resolved from the store.
struct PushTarget {
    apns_token: String,
    env: DeviceEnv,
    sender_handle: String,
}

impl ApnsPushSender {
    /// Production constructor: default APNs hosts and the default TLS
    /// client (HTTP/2 negotiated via ALPN — exactly what §7.2 requires).
    pub fn new(auth: ApnsAuth, pool: SqlitePool, topic: impl Into<String>) -> Self {
        let client = build_client().expect("build bounded APNs HTTP client");
        Self::with_parts(
            auth,
            pool,
            topic,
            client,
            DEFAULT_SANDBOX_BASE_URL,
            DEFAULT_PRODUCTION_BASE_URL,
        )
    }

    /// Shared production constructor used by `main`: the caller supplies the
    /// one parsed auth object and bounded pooled client used by all APNs paths.
    pub fn with_provider(
        provider: std::sync::Arc<ApnsProvider>,
        pool: SqlitePool,
        topic: impl Into<String>,
        sandbox_base_url: impl Into<String>,
        production_base_url: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            pool,
            topic: topic.into(),
            sandbox_base_url: sandbox_base_url.into(),
            production_base_url: production_base_url.into(),
        }
    }

    /// Full constructor — the documented TEST SEAM: inject a prebuilt
    /// `client` (e.g. one speaking cleartext HTTP/1.1 to a local stub) and
    /// the per-environment `base_url`s. Production code uses
    /// [`ApnsPushSender::new`].
    pub fn with_parts(
        auth: ApnsAuth,
        pool: SqlitePool,
        topic: impl Into<String>,
        client: reqwest::Client,
        sandbox_base_url: impl Into<String>,
        production_base_url: impl Into<String>,
    ) -> Self {
        Self::with_provider(
            std::sync::Arc::new(ApnsProvider::new(
                std::sync::Arc::new(auth),
                std::sync::Arc::new(client),
            )),
            pool,
            topic,
            sandbox_base_url,
            production_base_url,
        )
    }

    /// Shared-provider identity, exposed for wiring tests and diagnostics.
    pub fn provider(&self) -> std::sync::Arc<ApnsProvider> {
        self.provider.clone()
    }

    /// §7.2 / AC-SEC-4: the host matching the environment the token was
    /// registered for.
    fn base_url_for(&self, env: DeviceEnv) -> &str {
        match env {
            DeviceEnv::Sandbox => &self.sandbox_base_url,
            DeviceEnv::Production => &self.production_base_url,
        }
    }

    /// Resolve the recipient device's token+env and the sender's handle in
    /// one query. `Ok(None)` means the device row is gone or has no token —
    /// a transient inconsistency, NOT an APNs verdict.
    async fn lookup_target(
        &self,
        delivery: &Delivery,
        message: &Message,
    ) -> Result<Option<PushTarget>, sqlx::Error> {
        let row: Option<(Option<String>, DeviceEnv, String)> = sqlx::query_as(
            "SELECT d.apns_token, d.env, u.handle
             FROM devices d
             JOIN users u ON u.user_id = ?
             WHERE d.device_id = ?",
        )
        .bind(message.sender_user_id)
        .bind(delivery.recipient_device_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.and_then(|(apns_token, env, sender_handle)| {
            apns_token.map(|apns_token| PushTarget {
                apns_token,
                env,
                sender_handle,
            })
        }))
    }

    /// One HTTP attempt (called once per [`PushSender::send`] — retries
    /// are the handler path's job, see the module docs).
    async fn attempt_once(
        &self,
        target: &PushTarget,
        delivery: &Delivery,
        message: &Message,
    ) -> PushOutcome {
        let jwt = match self.provider.auth().provider_jwt() {
            Ok(jwt) => jwt,
            // Signing failures are local and transient-class (clock,
            // transient I/O): the row stays retryable.
            Err(err) => return PushOutcome::TemporaryFailure(format!("provider jwt: {err}")),
        };
        let body = payload::build_payload(delivery, message, &target.sender_handle, None);
        let expiration = (OffsetDateTime::now_utc() + PUSH_EXPIRATION).unix_timestamp();
        let url = format!(
            "{}/3/device/{}",
            self.base_url_for(target.env),
            target.apns_token
        );

        let response = match self
            .provider
            .client()
            .post(&url)
            .bearer_auth(jwt)
            .header("apns-topic", &self.topic)
            .header("apns-push-type", "alert")
            .header("apns-priority", "10")
            // §10 backpressure: a burst in one conversation coalesces into
            // one visible notification; stored rows are never coalesced.
            .header("apns-collapse-id", message.conversation_id.to_string())
            .header("apns-expiration", expiration.to_string())
            // §7.3: echoed back by APNs for end-to-end tracing.
            .header("apns-id", message.message_id.to_string())
            .json(&body)
            .send()
            .await
        {
            Ok(response) => response,
            // §13: strip the URL (it embeds the device token) before the error
            // reaches logs via the TemporaryFailure reason string.
            Err(err) => {
                return PushOutcome::TemporaryFailure(format!(
                    "apns request: {}",
                    err.without_url()
                ));
            }
        };

        let status = response.status();
        if status == StatusCode::OK {
            return PushOutcome::Delivered;
        }
        // APNs error bodies are `{"reason": "..."}`; fall back to the status
        // line when the body is absent or not that shape.
        let reason = response
            .json::<Value>()
            .await
            .ok()
            .and_then(|body| body["reason"].as_str().map(str::to_owned));
        map_error(status, reason.as_deref())
    }
}

/// §7 response mapping: `Unregistered`/`BadDeviceToken` on
/// `400`/`404`/`410` means the token is dead (terminal, reap it);
/// everything else is transient (retry with backoff).
fn map_error(status: StatusCode, reason: Option<&str>) -> PushOutcome {
    let dead_token = matches!(status.as_u16(), 400 | 404 | 410)
        && matches!(reason, Some("Unregistered" | "BadDeviceToken"));
    if dead_token {
        PushOutcome::Unregistered
    } else {
        // Do not copy APNs response content into logs or persisted failure
        // details; only the status is safe to retain.
        PushOutcome::TemporaryFailure(format!("apns request failed with HTTP {status}"))
    }
}

impl PushSender for ApnsPushSender {
    fn send<'a>(
        &'a self,
        delivery: &'a Delivery,
        message: &'a Message,
    ) -> Pin<Box<dyn Future<Output = PushOutcome> + Send + 'a>> {
        Box::pin(async move {
            match self.lookup_target(delivery, message).await {
                Ok(Some(target)) => self.attempt_once(&target, delivery, message).await,
                // Device row missing or token NULL: nothing to address.
                // Transient-class so the caller's retry policy may try
                // again; catch-up sync is unaffected either way (AC-DEL-2).
                Ok(None) => PushOutcome::TemporaryFailure(format!(
                    "device {} has no addressable apns token",
                    delivery.recipient_device_id
                )),
                Err(err) => PushOutcome::TemporaryFailure(format!("device lookup: {err}")),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §7 response mapping, pinned without any HTTP: dead-token verdicts
    /// are terminal; everything else is transient.
    #[test]
    fn response_mapping_table() {
        for status in [400, 404, 410] {
            for reason in ["Unregistered", "BadDeviceToken"] {
                let status = StatusCode::from_u16(status).expect("valid status");
                assert_eq!(
                    map_error(status, Some(reason)),
                    PushOutcome::Unregistered,
                    "{status} {reason} retires the token"
                );
            }
        }
        // 410 with a non-token reason is NOT a reaping verdict.
        assert!(matches!(
            map_error(StatusCode::GONE, Some("TopicDisallowed")),
            PushOutcome::TemporaryFailure(_)
        ));
        // 400 with a payload problem is transient (never silently dead).
        assert!(matches!(
            map_error(StatusCode::BAD_REQUEST, Some("PayloadTooLarge")),
            PushOutcome::TemporaryFailure(_)
        ));
        // 429 / 5xx / oddities: transient.
        for (status, reason) in [
            (StatusCode::TOO_MANY_REQUESTS, "TooManyRequests"),
            (StatusCode::INTERNAL_SERVER_ERROR, "InternalServerError"),
            (StatusCode::SERVICE_UNAVAILABLE, "ServiceUnavailable"),
        ] {
            assert!(matches!(
                map_error(status, Some(reason)),
                PushOutcome::TemporaryFailure(_)
            ));
        }
    }

    /// The §7.2 / AC-SEC-4 routing table.
    #[tokio::test]
    async fn base_url_follows_device_env() {
        use p256::pkcs8::EncodePrivateKey as _;

        let key = p256::SecretKey::random(&mut rand::rngs::OsRng);
        let pem = key
            .to_pkcs8_pem(p256::pkcs8::LineEnding::LF)
            .expect("pem")
            .to_string();
        let auth = ApnsAuth::new(pem.as_bytes(), "KEYID12345", "TEAMID1234").expect("auth");
        let sender = ApnsPushSender {
            provider: std::sync::Arc::new(ApnsProvider::new(
                std::sync::Arc::new(auth),
                std::sync::Arc::new(reqwest::Client::new()),
            )),
            pool: sqlx::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy pool"),
            topic: "com.example.app".to_owned(),
            sandbox_base_url: "https://sandbox.example".to_owned(),
            production_base_url: "https://prod.example".to_owned(),
        };
        assert_eq!(
            sender.base_url_for(DeviceEnv::Sandbox),
            "https://sandbox.example"
        );
        assert_eq!(
            sender.base_url_for(DeviceEnv::Production),
            "https://prod.example"
        );
    }
}
