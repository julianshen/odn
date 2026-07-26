//! Manual smoke test for APNs provider-token authentication (Task 5, AC-5.1;
//! spec §7.1–7.3).
//!
//! Signs a provider JWT from the `.p8` named by `APNS_KEY_PATH` /
//! `APNS_KEY_ID` / `APNS_TEAM_ID` and POSTs a minimal alert payload to a
//! deliberately invalid device token on the APNs **sandbox** host. The token
//! can never exist, so any response other than `403 InvalidProviderToken`
//! proves the JWT itself was accepted:
//!
//! * `400 BadDeviceToken` / `410 Unregistered` → authentication works.
//! * `403 InvalidProviderToken` → the provider JWT was rejected (auth
//!   broken: wrong key, Key ID, or Team ID).
//!
//! Run (never in CI — requires the human-provisioned `.p8`):
//!
//! ```sh
//! APNS_KEY_PATH=~/.secrets/AuthKey_XXXXXXXXXX.p8 \
//! APNS_KEY_ID=XXXXXXXXXX APNS_TEAM_ID=YYYYYYYYYY \
//! cargo run --bin apns_smoke
//! ```
//!
//! Exit codes: `0` authenticated (400/410), `1` request failed or unexpected
//! status (including 403), `2` configuration error (missing env vars, or an
//! unreadable/invalid key file).

use std::process::ExitCode;

use imessage_server::apns::{
    auth::{ApnsAuth, AuthError},
    build_client,
};

/// APNs development environment (spec §7.2).
const APNS_SANDBOX: &str = "https://api.sandbox.push.apple.com";

/// Well-formed but deliberately nonexistent device token: APNs must answer
/// `400 BadDeviceToken` (or `410`) rather than `403 InvalidProviderToken`.
const INVALID_DEVICE_TOKEN: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

#[tokio::main]
async fn main() -> ExitCode {
    let auth = match ApnsAuth::from_env() {
        Ok(auth) => auth,
        Err(AuthError::MissingEnv(vars)) => {
            eprintln!(
                "apns_smoke: missing required APNs environment variables: {}",
                vars.join(", ")
            );
            return ExitCode::from(2);
        }
        Err(_) => {
            eprintln!("apns_smoke: APNs configuration is unavailable or invalid");
            return ExitCode::from(2);
        }
    };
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
    // The bundle id is provisioned by a human alongside the .p8 (Task 5);
    // until then any topic works for this smoke — a 400 proves auth either
    // way. Set APNS_TOPIC once the real App ID exists.
    let topic =
        std::env::var("APNS_TOPIC").unwrap_or_else(|_| "com.example.imessage-replica".to_string());
    let payload = serde_json::json!({
        "aps": {
            "alert": { "title": "apns_smoke", "body": "provider auth smoke test" }
        }
    });
    let url = format!("{APNS_SANDBOX}/3/device/{INVALID_DEVICE_TOKEN}");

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
    println!("APNs sandbox response: HTTP {status}");

    match status.as_u16() {
        400 | 410 => {
            println!(
                "interpretation: {status} => APNs ACCEPTED the provider JWT and only rejected \
                 the (deliberately invalid) device token — provider authentication works. \
                 AC-5.1 PASS"
            );
            ExitCode::SUCCESS
        }
        403 => {
            println!(
                "interpretation: 403 InvalidProviderToken => APNs REJECTED the provider JWT — \
                 authentication is broken (check APNS_KEY_PATH / APNS_KEY_ID / APNS_TEAM_ID). \
                 AC-5.1 FAIL"
            );
            ExitCode::FAILURE
        }
        other => {
            println!(
                "interpretation: unexpected status {other}; expected 400/410 (authenticated) \
                 or 403 (auth broken) — investigate before treating auth as working."
            );
            ExitCode::FAILURE
        }
    }
}
