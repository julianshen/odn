use std::sync::Arc;

use imessage_server::api::{AppState, devices::PlaceholderEnvValidator};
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

    let app = imessage_server::build_app_with_state(AppState::new(
        pool,
        Arc::new(PlaceholderEnvValidator),
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000")
        .await
        .expect("bind 127.0.0.1:3000");
    tracing::info!(addr = %listener.local_addr().expect("local addr"), "imessage-server listening");

    axum::serve(listener, app).await.expect("serve");
}
