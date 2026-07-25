use std::sync::Arc;

use imessage_server::{
    api::{AppState, devices::PlaceholderEnvValidator},
    apns::FakePushSender,
};
use tracing_subscriber::{EnvFilter, fmt};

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

    // The fake sender records pushes without contacting APNs; the real
    // HTTP/2 sender replaces it in Task 6.
    let app = imessage_server::build_app_with_state(AppState::new(
        pool,
        Arc::new(PlaceholderEnvValidator),
        Arc::new(FakePushSender::default()),
        dev_endpoints,
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000")
        .await
        .expect("bind 127.0.0.1:3000");
    tracing::info!(addr = %listener.local_addr().expect("local addr"), "imessage-server listening");

    axum::serve(listener, app).await.expect("serve");
}
