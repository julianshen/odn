//! Library surface of the iMessage-replica delivery server.
//!
//! `build_app` is shared between the binary (`src/main.rs`) and the
//! integration tests (`tests/`) so both serve the identical router.

use axum::{Json, Router, routing::get};
use serde_json::{Value, json};

/// Health check: `GET /healthz` → `200 OK` with `{"status":"ok"}`.
async fn healthz() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

/// Build the application router.
pub fn build_app() -> Router {
    Router::new().route("/healthz", get(healthz))
}
