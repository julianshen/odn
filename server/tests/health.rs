//! AC-1.2 — Given the server crate, when `cd server && cargo test` runs,
//! then all tests pass including the `/healthz` check below.

use imessage_server::build_app;

/// ac_1_2_healthz_returns_ok: `GET /healthz` responds HTTP 200 with the
/// JSON body `{"status":"ok"}`.
#[tokio::test]
async fn ac_1_2_healthz_returns_ok() {
    let app = build_app();

    // Spin the app on an ephemeral port.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve app");
    });

    let resp = reqwest::get(format!("http://{addr}/healthz"))
        .await
        .expect("GET /healthz");

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = resp.json().await.expect("JSON body");
    assert_eq!(body, serde_json::json!({"status": "ok"}));
}
