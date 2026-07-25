//! APNs token-environment validator tests use only a local HTTP stub.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
    routing::any,
};
use imessage_server::{
    api::devices::{ApnsTokenEnvValidator, TokenEnvError, TokenEnvValidator, TokenEnvVerdict},
    apns::{ApnsProvider, auth::ApnsAuth, sender::ApnsPushSender},
    store::DeviceEnv,
};
use p256::SecretKey;
use p256::pkcs8::{EncodePrivateKey, LineEnding};
use serde_json::{Value, json};

const TOPIC: &str = "com.example.imessage-replica";

#[derive(Clone, Default)]
struct StubState {
    status: Arc<Mutex<StatusCode>>,
    reason: Arc<Mutex<Option<String>>>,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
}

#[derive(Clone)]
struct CapturedRequest {
    path: String,
    headers: HeaderMap,
    body: Value,
}

async fn stub(
    State(state): State<StubState>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let body: Value = serde_json::from_slice(&body).expect("validator sends JSON");
    state
        .requests
        .lock()
        .expect("requests lock")
        .push(CapturedRequest {
            path: uri.path().to_owned(),
            headers,
            body,
        });
    let status = *state.status.lock().expect("status lock");
    let reason = state.reason.lock().expect("reason lock").clone();
    match reason {
        Some(reason) => (status, axum::Json(json!({"reason": reason}))).into_response(),
        None => (status, axum::Json(json!({}))).into_response(),
    }
}

async fn spawn_stub(state: StubState) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let addr = listener.local_addr().expect("stub address");
    tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route("/{*path}", any(stub)).with_state(state),
        )
        .await
        .expect("serve stub");
    });
    addr
}

fn auth() -> ApnsAuth {
    let key = SecretKey::random(&mut rand::rngs::OsRng);
    let pem = key
        .to_pkcs8_pem(LineEnding::LF)
        .expect("encode throwaway key");
    ApnsAuth::new(pem.as_bytes(), "TESTKEYID1", "TEAMID12345").expect("parse throwaway key")
}

fn validator(addr: SocketAddr) -> ApnsTokenEnvValidator {
    ApnsTokenEnvValidator::with_parts(
        auth(),
        TOPIC,
        reqwest::Client::new(),
        format!("http://{addr}/sandbox"),
        format!("http://{addr}/production"),
    )
}

async fn validate(
    validator: &ApnsTokenEnvValidator,
    token: &str,
    env: DeviceEnv,
) -> Result<TokenEnvVerdict, TokenEnvError> {
    validator.validate(token, env).await
}

#[tokio::test]
async fn routes_each_environment_to_its_configured_base_url() {
    let state = StubState {
        status: Arc::new(Mutex::new(StatusCode::OK)),
        ..StubState::default()
    };
    let addr = spawn_stub(state.clone()).await;
    let validator = validator(addr);

    assert!(matches!(
        validate(&validator, "sandbox-token", DeviceEnv::Sandbox).await,
        Ok(TokenEnvVerdict::Valid)
    ));
    assert!(matches!(
        validate(&validator, "production-token", DeviceEnv::Production).await,
        Ok(TokenEnvVerdict::Valid)
    ));

    let requests = state.requests.lock().expect("requests lock");
    assert_eq!(requests.len(), 2);
    assert!(requests[0].path.starts_with("/sandbox/3/device/"));
    assert!(requests[1].path.starts_with("/production/3/device/"));
}

#[tokio::test]
async fn sends_silent_background_validation_probe_with_provider_auth() {
    let state = StubState {
        status: Arc::new(Mutex::new(StatusCode::OK)),
        ..StubState::default()
    };
    let addr = spawn_stub(state.clone()).await;
    let validator = validator(addr);

    assert!(matches!(
        validate(&validator, "probe-token", DeviceEnv::Sandbox).await,
        Ok(TokenEnvVerdict::Valid)
    ));

    let requests = state.requests.lock().expect("requests lock");
    let request = &requests[0];
    assert_eq!(
        request
            .headers
            .get("apns-topic")
            .and_then(|v| v.to_str().ok()),
        Some(TOPIC)
    );
    assert_eq!(
        request
            .headers
            .get("apns-push-type")
            .and_then(|v| v.to_str().ok()),
        Some("background")
    );
    assert_eq!(
        request
            .headers
            .get("apns-priority")
            .and_then(|v| v.to_str().ok()),
        Some("5")
    );
    assert_eq!(
        request
            .headers
            .get("apns-expiration")
            .and_then(|v| v.to_str().ok()),
        Some("0")
    );
    assert!(
        request
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|value| value
                .strip_prefix("Bearer ")
                .is_some_and(|jwt| !jwt.is_empty()))
    );
    assert_eq!(request.body, json!({"aps": {"content-available": 1}}));
}

#[tokio::test]
async fn distinguishes_apns_token_verdicts() {
    for (reason, verdict) in [
        ("DeviceTokenNotForTopic", TokenEnvVerdict::Mismatch),
        ("BadDeviceToken", TokenEnvVerdict::InvalidToken),
        ("Unregistered", TokenEnvVerdict::InvalidToken),
    ] {
        let state = StubState {
            status: Arc::new(Mutex::new(StatusCode::BAD_REQUEST)),
            reason: Arc::new(Mutex::new(Some(reason.to_owned()))),
            ..StubState::default()
        };
        let addr = spawn_stub(state).await;
        assert!(matches!(
            validate(&validator(addr), "probe-token", DeviceEnv::Sandbox).await,
            Ok(actual) if actual == verdict
        ));
    }
}

#[tokio::test]
async fn shared_provider_supplies_consistent_configuration() {
    let provider = Arc::new(ApnsProvider::new(
        Arc::new(auth()),
        reqwest::Client::new(),
        TOPIC,
        "https://sandbox.example",
        "https://production.example",
    ));
    let validator = ApnsTokenEnvValidator::with_provider(provider.clone());
    let sender = ApnsPushSender::with_provider(
        provider,
        sqlx::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy pool"),
    );

    assert_eq!(validator.provider().topic(), TOPIC);
    assert_eq!(
        sender.provider().base_url_for(DeviceEnv::Production),
        "https://production.example"
    );
}

#[tokio::test]
async fn maps_auth_rate_limit_server_and_transport_failures_to_safe_errors() {
    for (status, reason) in [
        (StatusCode::FORBIDDEN, "InvalidProviderToken"),
        (StatusCode::TOO_MANY_REQUESTS, "TooManyRequests"),
        (StatusCode::INTERNAL_SERVER_ERROR, "InternalServerError"),
    ] {
        let state = StubState {
            status: Arc::new(Mutex::new(status)),
            reason: Arc::new(Mutex::new(Some(reason.to_owned()))),
            ..StubState::default()
        };
        let addr = spawn_stub(state).await;
        assert!(
            validate(&validator(addr), "secret-token", DeviceEnv::Sandbox)
                .await
                .is_err()
        );
    }

    let transport = ApnsTokenEnvValidator::with_parts(
        auth(),
        TOPIC,
        reqwest::Client::new(),
        "http://127.0.0.1:0/sandbox",
        "http://127.0.0.1:0/production",
    );
    let error = validate(&transport, "secret-token", DeviceEnv::Sandbox)
        .await
        .expect_err("closed local port is unavailable");
    let display = error.to_string();
    assert!(!display.contains("secret-token"));
    assert!(!display.contains("127.0.0.1:0"));
}

#[tokio::test]
async fn does_not_treat_arbitrary_bad_request_as_valid() {
    let state = StubState {
        status: Arc::new(Mutex::new(StatusCode::BAD_REQUEST)),
        reason: Arc::new(Mutex::new(Some("PayloadTooLarge".to_owned()))),
        ..StubState::default()
    };
    let addr = spawn_stub(state).await;
    assert!(
        validate(&validator(addr), "probe-token", DeviceEnv::Sandbox)
            .await
            .is_err()
    );
}
