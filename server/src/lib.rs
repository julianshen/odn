//! Library surface of the iMessage-replica delivery server.
//!
//! `build_app` is shared between the binary (`src/main.rs`) and the
//! integration tests (`tests/`) so both serve the identical router.

use std::str::FromStr;

use axum::{Json, Router, routing::get};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

pub mod store;

/// Health check: `GET /healthz` → `200 OK` with `{"status":"ok"}`.
async fn healthz() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

/// Build the application router.
pub fn build_app() -> Router {
    Router::new().route("/healthz", get(healthz))
}

/// Build an SQLite connection pool for `db_url` (e.g. `sqlite:./data.db`)
/// and run the embedded migrations (`migrations/`) against it.
///
/// The database file is created when missing and foreign-key enforcement is
/// enabled so the §4.1 REFERENCES clauses are actually checked.
pub async fn build_pool(db_url: &str) -> Result<SqlitePool, sqlx::Error> {
    let options = SqliteConnectOptions::from_str(db_url)?
        .create_if_missing(true)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new().connect_with(options).await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}
