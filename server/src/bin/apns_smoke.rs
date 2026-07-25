//! Manual smoke test for APNs provider-token authentication (Task 5, AC-5.1;
//! spec §7.1–7.3).
//!
//! Signs a provider JWT from the `.p8` named by `APNS_KEY_PATH` /
//! `APNS_KEY_ID` / `APNS_TEAM_ID` and POSTs a minimal alert payload to a
//! deliberately invalid device token on the APNs host selected by `APNS_ENV`.
//! The token
//! can never exist, so only an APNs response with the expected token-rejection
//! reason proves the JWT itself was accepted:
//!
//! * `400 BadDeviceToken` / `410 Unregistered` → authentication works.
//! * Any other status or reason → authentication is not proven.
//!
//! Run (never in CI — requires the human-provisioned `.p8`):
//!
//! ```sh
//! APNS_ENV=sandbox APNS_TOPIC=com.example.imessage-replica \
//! APNS_KEY_PATH=~/.secrets/AuthKey_XXXXXXXXXX.p8 \
//! APNS_KEY_ID=XXXXXXXXXX APNS_TEAM_ID=YYYYYYYYYY \
//! cargo run --bin apns_smoke
//! ```
//!
//! Exit codes: `0` authenticated (expected `BadDeviceToken` or
//! `Unregistered` reason), `1` request failed or unexpected response,
//! `2` configuration error (missing env vars, or an unreadable/invalid key
//! file).

use std::process::ExitCode;

use reqwest::StatusCode;
use serde_json::Value;

use imessage_server::{
    apns::{
        DEFAULT_PRODUCTION_BASE_URL, DEFAULT_SANDBOX_BASE_URL,
        auth::{ApnsAuth, AuthError},
        build_client,
    },
    parse_apns_env,
    store::DeviceEnv,
};

/// Environment variable holding the APNs app bundle id.
const ENV_TOPIC: &str = "APNS_TOPIC";

/// Well-formed but deliberately nonexistent device token: APNs must answer
/// `400 BadDeviceToken` (or `410`) rather than `403 InvalidProviderToken`.
const INVALID_DEVICE_TOKEN: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

#[tokio::main]
async fn main() -> ExitCode {
    let configured_env = match std::env::var("APNS_ENV") {
        Ok(value) => match parse_apns_env(&value) {
            Ok(env) => Some(env),
            Err(error) => {
                eprintln!("apns_smoke: {error}");
                return ExitCode::from(2);
            }
        },
        Err(_) => None,
    };
    let topic = match std::env::var(ENV_TOPIC) {
        Ok(topic) if !topic.trim().is_empty() => Some(topic),
        _ => None,
    };
    let mut missing = Vec::new();
    if configured_env.is_none() {
        missing.push("APNS_ENV");
    }
    if topic.is_none() {
        missing.push(ENV_TOPIC);
    }

    let auth = match ApnsAuth::from_env() {
        Ok(auth) => Some(auth),
        Err(AuthError::MissingEnv(vars)) => {
            missing.extend(vars);
            None
        }
        Err(_) => {
            if !missing.is_empty() {
                eprintln!(
                    "apns_smoke: missing required APNs environment variables: {}",
                    missing.join(", ")
                );
            } else {
                eprintln!("apns_smoke: APNs configuration is unavailable or invalid");
            }
            return ExitCode::from(2);
        }
    };
    if !missing.is_empty() {
        eprintln!(
            "apns_smoke: missing required APNs environment variables: {}",
            missing.join(", ")
        );
        return ExitCode::from(2);
    }
    let configured_env = configured_env.expect("APNS_ENV was checked present");
    let topic = topic.expect("APNS_TOPIC was checked present");
    let auth = auth.expect("APNs auth was checked present");
    let jwt = match auth.provider_jwt() {
        Ok(jwt) => jwt,
        Err(_) => {
            eprintln!("apns_smoke: could not sign the provider JWT");
            return ExitCode::from(2);
        }
    };

    // APNs speaks HTTP/2 over TLS negotiated via ALPN ("h2"); the shared
    // bounded builder preserves that negotiation while preventing an
    // indefinitely hanging smoke request.
    let client = match build_client() {
        Ok(client) => client,
        Err(_) => {
            eprintln!("apns_smoke: could not build bounded HTTP client");
            return ExitCode::from(2);
        }
    };
    let payload = serde_json::json!({
        "aps": {
            "alert": { "title": "apns_smoke", "body": "provider auth smoke test" }
        }
    });
    let base_url = base_url_for(configured_env);
    let url = format!("{base_url}/3/device/{INVALID_DEVICE_TOKEN}");

    let response = match client
        .post(&url)
        .bearer_auth(&jwt)
        .header("apns-topic", &topic)
        .header("apns-push-type", "alert")
        .header("apns-priority", "10")
        .json(&payload)
        .send()
        .await
    {
        Ok(response) => response,
        Err(_) => {
            eprintln!("apns_smoke: APNs request unavailable");
            return ExitCode::FAILURE;
        }
    };

    let status = response.status();
    let reason = response
        .json::<Value>()
        .await
        .ok()
        .and_then(|body| body["reason"].as_str().map(str::to_owned));
    println!("APNs {configured_env:?} response: HTTP {status}");

    if is_authenticated_token_rejection(status, reason.as_deref()) {
        println!(
            "interpretation: APNs accepted the provider JWT and rejected only the \
             deliberately invalid device token — provider authentication works."
        );
        ExitCode::SUCCESS
    } else {
        println!(
            "interpretation: response was not an expected BadDeviceToken or Unregistered \
             token rejection; provider authentication is not proven."
        );
        ExitCode::FAILURE
    }
}

fn base_url_for(env: DeviceEnv) -> &'static str {
    match env {
        DeviceEnv::Sandbox => DEFAULT_SANDBOX_BASE_URL,
        DeviceEnv::Production => DEFAULT_PRODUCTION_BASE_URL,
    }
}

fn is_authenticated_token_rejection(status: StatusCode, reason: Option<&str>) -> bool {
    matches!(
        (status, reason),
        (StatusCode::BAD_REQUEST, Some("BadDeviceToken"))
            | (StatusCode::GONE, Some("Unregistered"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke_shares_strict_env_parser_and_selects_host() {
        assert_eq!(parse_apns_env("sandbox"), Ok(DeviceEnv::Sandbox));
        assert_eq!(parse_apns_env("production"), Ok(DeviceEnv::Production));
        for value in ["", " sandbox ", "SANDBOX", "staging"] {
            assert!(parse_apns_env(value).is_err(), "accepted {value:?}");
        }
        assert_eq!(base_url_for(DeviceEnv::Sandbox), DEFAULT_SANDBOX_BASE_URL);
        assert_eq!(
            base_url_for(DeviceEnv::Production),
            DEFAULT_PRODUCTION_BASE_URL
        );
    }

    #[test]
    fn smoke_accepts_only_expected_token_rejection_reasons() {
        assert!(is_authenticated_token_rejection(
            StatusCode::BAD_REQUEST,
            Some("BadDeviceToken")
        ));
        assert!(is_authenticated_token_rejection(
            StatusCode::GONE,
            Some("Unregistered")
        ));
        assert!(!is_authenticated_token_rejection(
            StatusCode::BAD_REQUEST,
            Some("PayloadTooLarge")
        ));
        assert!(!is_authenticated_token_rejection(
            StatusCode::GONE,
            Some("TopicDisallowed")
        ));
        assert!(!is_authenticated_token_rejection(
            StatusCode::BAD_REQUEST,
            Some("Unregistered")
        ));
        assert!(!is_authenticated_token_rejection(
            StatusCode::GONE,
            Some("BadDeviceToken")
        ));
        assert!(!is_authenticated_token_rejection(StatusCode::OK, None));
    }
}
