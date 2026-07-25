//! Library surface of the iMessage-replica delivery server.
//!
//! `build_app` is shared between the binary (`src/main.rs`) and the
//! integration tests (`tests/`) so both serve the identical router.

use std::str::FromStr;

use axum::{Json, Router, routing::get};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

pub mod api;
pub mod apns;
pub mod store;
pub mod worker;

/// Parse the server-owned APNs environment configuration. The same exact
/// parser is used by the server and the manual smoke binary so they cannot
/// silently disagree about supported values.
pub fn parse_apns_env(value: &str) -> Result<store::DeviceEnv, String> {
    match value {
        "sandbox" => Ok(store::DeviceEnv::Sandbox),
        "production" => Ok(store::DeviceEnv::Production),
        other => Err(format!(
            "APNS_ENV must be exactly sandbox or production, got {other:?}"
        )),
    }
}

/// Health check: `GET /healthz` → `200 OK` with `{"status":"ok"}`.
async fn healthz() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

/// Build the base application router (no state): just the health check.
pub fn build_app() -> Router {
    Router::new().route("/healthz", get(healthz))
}

/// Build the full application router: the health check plus the
/// bearer-authenticated v1 API (Task 3, spec §11) wired to `state`.
pub fn build_app_with_state(state: api::AppState) -> Router {
    build_app().merge(api::router(state))
}

/// Build an SQLite connection pool for `db_url` (e.g. `sqlite:./data.db`)
/// and run the embedded migrations (`migrations/`) against it.
///
/// The database file is created when missing and foreign-key enforcement is
/// enabled so the §4.1 REFERENCES clauses are actually checked. A 5 s
/// `busy_timeout` makes a contending writer wait for the current write
/// transaction instead of failing immediately with `SQLITE_BUSY`.
pub async fn build_pool(db_url: &str) -> Result<SqlitePool, sqlx::Error> {
    let options = SqliteConnectOptions::from_str(db_url)?
        .create_if_missing(true)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = SqlitePoolOptions::new().connect_with(options).await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}
