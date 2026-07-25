use std::sync::Arc;

use imessage_server::{
    api::{
        AppState,
        devices::{ConfiguredEnvValidator, DevAllowAllEnvValidator, TokenEnvValidator},
    },
    apns::{
        ApnsProvider, FakePushSender, PushSender,
        auth::{ApnsAuth, ENV_KEY_ID, ENV_KEY_PATH, ENV_TEAM_ID},
        build_client,
        sender::{ApnsPushSender, ENV_TOPIC},
    },
    store::DeviceEnv,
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

fn parse_apns_env(value: &str) -> Result<DeviceEnv, String> {
    match value {
        "sandbox" => Ok(DeviceEnv::Sandbox),
        "production" => Ok(DeviceEnv::Production),
        other => Err(format!(
            "APNS_ENV must be exactly sandbox or production, got {other:?}"
        )),
    }
}

fn configured_env_from_env() -> Result<DeviceEnv, String> {
    let value = std::env::var("APNS_ENV")
        .map_err(|_| "APNS_ENV is required and must be exactly sandbox or production".to_owned())?;
    parse_apns_env(&value)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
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

    // APNs is fail-closed by default. Explicit dev mode always uses the
    // allow-all validator and fake sender, without loading production keys.
    let configured_env = if dev_endpoints {
        None
    } else {
        Some(configured_env_from_env()?)
    };
    let auth_configured = [ENV_KEY_PATH, ENV_KEY_ID, ENV_TEAM_ID]
        .into_iter()
        .all(|name| std::env::var(name).is_ok_and(|value| !value.trim().is_empty()));
    let topic = topic_from_env();
    let (env_validator, push_sender): (Arc<dyn TokenEnvValidator>, Arc<dyn PushSender>) =
        if dev_endpoints {
            tracing::warn!(
                "dev APNs mode enabled; using allow-all token validation and fake delivery"
            );
            (
                Arc::new(DevAllowAllEnvValidator),
                Arc::new(FakePushSender::default()),
            )
        } else if auth_configured && topic.is_some() {
            let auth = Arc::new(
                ApnsAuth::from_env()
                    .map_err(|_| "APNs provider authentication configuration is invalid")?,
            );
            let client = build_client().map_err(|_| "could not build bounded APNs HTTP client")?;
            let topic = topic.expect("checked present");
            let provider = Arc::new(ApnsProvider::with_defaults(auth, client, topic.clone()));
            let configured_env = configured_env.expect("non-dev APNS_ENV was parsed");
            tracing::info!(%topic, ?configured_env, "APNs configured; using provider delivery");
            (
                Arc::new(ConfiguredEnvValidator::new(configured_env)),
                Arc::new(ApnsPushSender::with_provider(provider, pool.clone())),
            )
        } else {
            return Err(
                "APNS_ENV, APNs credentials, and APNS_TOPIC are required; set IMESSAGE_DEV_ENDPOINTS=1 only for dev mode"
                    .into(),
            );
        };

    let app = imessage_server::build_app_with_state(AppState::new(
        pool,
        env_validator,
        push_sender,
        dev_endpoints,
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000")
        .await
        .expect("bind 127.0.0.1:3000");
    tracing::info!(addr = %listener.local_addr().expect("local addr"), "imessage-server listening");

    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apns_env_parser_accepts_only_supported_values() {
        assert_eq!(parse_apns_env("sandbox"), Ok(DeviceEnv::Sandbox));
        assert_eq!(parse_apns_env("production"), Ok(DeviceEnv::Production));
        for value in ["", " staging ", " sandbox ", "SANDBOX", "prod"] {
            assert!(
                parse_apns_env(value).is_err(),
                "accepted invalid APNS_ENV {value:?}"
            );
        }
    }
}
