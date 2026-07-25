use std::sync::Arc;

use imessage_server::{
    api::{AppState, devices::PlaceholderEnvValidator},
    apns::{
        FakePushSender, PushSender,
        auth::ApnsAuth,
        sender::{ApnsPushSender, ENV_TOPIC},
    },
};
use tracing_subscriber::{EnvFilter, fmt};

/// `APNS_TOPIC` (§7.3 `apns-topic`, the app bundle id), or `None` when
/// unset or blank.
fn topic_from_env() -> Option<String> {
    match std::env::var(ENV_TOPIC) {
        Ok(topic) if !topic.trim().is_empty() => Some(topic),
        _ => None,
    }
}

#[tokio::main]
async fn main() {
    fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let pool = imessage_server::build_pool("sqlite:./data.db")
        .await
        .expect("build sqlite pool (sqlite:./data.db)");
    tracing::info!("database ready (sqlite:./data.db)");

    // Dev-only bootstrap endpoints (`POST /v1/dev/token`) are OFF by
    // default; set IMESSAGE_DEV_ENDPOINTS=1 to enable them. The endpoint
    // hands a bearer token to anyone who asks — never enable beyond dev.
    let dev_endpoints = std::env::var("IMESSAGE_DEV_ENDPOINTS").as_deref() == Ok("1");
    if dev_endpoints {
        tracing::warn!(
            "dev endpoints enabled (IMESSAGE_DEV_ENDPOINTS=1): /v1/dev/token is exposed"
        );
    }

    // Push sender (Task 6): the real APNs HTTP/2 sender requires BOTH the
    // Task 5 provider-auth env vars (APNS_KEY_PATH / APNS_KEY_ID /
    // APNS_TEAM_ID) AND APNS_TOPIC (the app bundle id, §7.3 apns-topic).
    // Without either, fall back to the fake so the dev flow keeps working
    // with no Apple assets provisioned — pushes are recorded, not sent.
    let push_sender: Arc<dyn PushSender> = match (ApnsAuth::from_env(), topic_from_env()) {
        (Ok(auth), Some(topic)) => {
            tracing::info!(%topic, "apns configured; using the real ApnsPushSender");
            Arc::new(ApnsPushSender::new(auth, pool.clone(), topic))
        }
        (auth_result, topic) => {
            if let Err(err) = auth_result {
                tracing::warn!(error = %err, "apns provider auth not configured");
            }
            if topic.is_none() {
                tracing::warn!("{ENV_TOPIC} not set");
            }
            tracing::warn!("falling back to FakePushSender: pushes are recorded, not delivered");
            Arc::new(FakePushSender::default())
        }
    };

    let app = imessage_server::build_app_with_state(AppState::new(
        pool,
        Arc::new(PlaceholderEnvValidator),
        push_sender,
        dev_endpoints,
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000")
        .await
        .expect("bind 127.0.0.1:3000");
    tracing::info!(addr = %listener.local_addr().expect("local addr"), "imessage-server listening");

    axum::serve(listener, app).await.expect("serve");
}
