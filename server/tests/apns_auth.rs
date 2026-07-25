//! Task 5 (spec §7.1, §13, §16.5 AC-SEC-3) — APNs provider token auth.
//!
//! * `ac_5_2_jwt_refresh_and_redaction` — JWT caching/refresh semantics and
//!   the guarantee that `.p8` key material (and the bearer JWT itself) never
//!   reaches the logs. Maps §16.5 AC-SEC-3. Regression: Yes [R].
//! * `apns_smoke_reports_missing_env_and_exits_2` — startup config errors
//!   name exactly the unset variables and exit with code 2. Exercises the
//!   real `apns_smoke` binary in a subprocess, so this test binary never
//!   mutates its own process-global environment (which is `unsafe` — and
//!   racy under parallel tests — on edition 2024).
//!
//! The ES256 key is a throwaway P-256 key generated per test run and written
//! to a tempdir; no key material is ever committed (SPEC Boundaries).

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use imessage_server::apns::auth::{ApnsAuth, Clock};
use p256::SecretKey;
use p256::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};

const TEST_KEY_ID: &str = "TESTKEYID1";
const TEST_TEAM_ID: &str = "TEAMID12345";

/// Throwaway P-256 key material for one test run. The tempdir (and thus the
/// `.p8` file) is deleted when this value drops.
struct TestKey {
    _dir: tempfile::TempDir,
    pem: String,
    public_pem: String,
}

/// Generate a fresh ES256 keypair exactly like Apple's `.p8` in shape:
/// PKCS#8 PEM (`-----BEGIN PRIVATE KEY-----`).
fn generate_test_key() -> TestKey {
    let dir = tempfile::tempdir().expect("create tempdir");
    let secret = SecretKey::random(&mut rand::rngs::OsRng);
    let pem = secret
        .to_pkcs8_pem(LineEnding::LF)
        .expect("pkcs8 pem encode")
        .to_string();
    let public_pem = secret
        .public_key()
        .to_public_key_pem(LineEnding::LF)
        .expect("spki pem encode");
    let p8_path: PathBuf = dir.path().join("apns-test-key.p8");
    std::fs::write(&p8_path, &pem).expect("write throwaway .p8");
    TestKey {
        _dir: dir,
        pem,
        public_pem,
    }
}

/// Test clock with a manually advanced offset (Task 5, AC-5.2): ages the JWT
/// cache instantly and shifts `iat` by the same amount, so refresh tests are
/// deterministic — no sleeps, no reliance on signature randomness.
#[derive(Debug, Default)]
struct OffsetClock {
    offset_secs: AtomicU64,
}

impl OffsetClock {
    fn advance(&self, delta: Duration) {
        self.offset_secs
            .fetch_add(delta.as_secs(), Ordering::SeqCst);
    }
}

impl Clock for OffsetClock {
    fn unix_secs(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_secs()
            + self.offset_secs.load(Ordering::SeqCst)
    }

    fn instant(&self) -> Instant {
        Instant::now() + Duration::from_secs(self.offset_secs.load(Ordering::SeqCst))
    }
}

/// In-memory tracing sink: lets the test scan every emitted log line for
/// leaked key material.
#[derive(Clone, Default)]
struct LogCapture {
    buf: Arc<Mutex<Vec<u8>>>,
}

impl LogCapture {
    fn contents(&self) -> String {
        String::from_utf8_lossy(&self.buf.lock().expect("log buffer poisoned")).into_owned()
    }
}

impl std::io::Write for LogCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.buf
            .lock()
            .expect("log buffer poisoned")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
    type Writer = LogCapture;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// AC-5.2 — *Given* the server starts with valid config, *when* the provider
/// JWT is generated twice 51 minutes apart, *then* two distinct JWTs are
/// produced, and within any 50-minute window the same cached JWT is reused;
/// the `.p8` bytes never appear in any log line (maps §16.5 AC-SEC-3).
#[test]
fn ac_5_2_jwt_refresh_and_redaction() {
    let capture = LogCapture::default();
    // Only this test installs a tracing subscriber in this test binary.
    let _ = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .try_init();

    let key = generate_test_key();
    let pem_body_joined: String = key
        .pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();

    let clock = Arc::new(OffsetClock::default());
    let auth =
        ApnsAuth::with_clock_for_test(key.pem.as_bytes(), TEST_KEY_ID, TEST_TEAM_ID, clock.clone())
            .expect("throwaway key parses as PKCS#8 ES256");

    let started_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_secs();

    // (a) Within the cache window the SAME JWT is reused.
    let jwt1 = auth.provider_jwt().expect("first provider jwt");
    let jwt2 = auth.provider_jwt().expect("second provider jwt");
    assert_eq!(
        jwt1, jwt2,
        "within the 50-minute window the cached JWT must be reused (AC-SEC-3: not \
         regenerated more often than needed)"
    );

    // (b) Aging the cache past 50 minutes forces a refresh → a DIFFERENT JWT.
    clock.advance(Duration::from_secs(51 * 60));
    let jwt3 = auth.provider_jwt().expect("refreshed provider jwt");
    assert_ne!(
        jwt1, jwt3,
        "once the cache is older than 50 minutes a new JWT must be signed"
    );
    // …and the refreshed JWT is itself reused within its own window.
    clock.advance(Duration::from_secs(10 * 60));
    let jwt4 = auth.provider_jwt().expect("cached refreshed jwt");
    assert_eq!(
        jwt3, jwt4,
        "the refreshed JWT must be cached and reused within its own 50-minute window"
    );

    // (c) Header and claims carry the configured identity; signature verifies
    // against the throwaway public key.
    let header = jsonwebtoken::decode_header(&jwt3).expect("decode jwt header");
    assert_eq!(header.alg, jsonwebtoken::Algorithm::ES256);
    assert_eq!(
        header.kid.as_deref(),
        Some(TEST_KEY_ID),
        "kid header must be APNS_KEY_ID"
    );

    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::ES256);
    // Provider tokens carry iss+iat only; the default exp requirement does
    // not apply.
    validation.required_spec_claims = Default::default();
    validation.validate_exp = false;
    let decoding_key =
        jsonwebtoken::DecodingKey::from_ec_pem(key.public_pem.as_bytes()).expect("public key pem");
    let token_data = jsonwebtoken::decode::<serde_json::Value>(&jwt3, &decoding_key, &validation)
        .expect("signature verifies and claims decode");
    assert_eq!(
        token_data.claims["iss"],
        serde_json::Value::from(TEST_TEAM_ID),
        "iss claim must be APNS_TEAM_ID"
    );
    let iat = token_data.claims["iat"]
        .as_u64()
        .expect("iat claim is an unsigned integer");
    let expected_iat = started_secs + 51 * 60;
    assert!(
        iat.abs_diff(expected_iat) <= 5,
        "iat {iat} should be within 5s of signing time {expected_iat}"
    );

    // (d) Redaction: exercise the Debug path through the log pipeline, then
    // scan everything the process logged.
    tracing::info!(auth = ?auth, "deliberately logging auth state to prove redaction");
    let logs = capture.contents();
    assert!(
        logs.contains("<redacted>"),
        "the redaction marker must appear — proving the Debug path was exercised:\n{logs}"
    );
    assert!(
        !logs.contains(key.pem.as_str()),
        "the full PEM must never appear in logs:\n{logs}"
    );
    assert!(
        !logs.contains(&pem_body_joined),
        "the base64 key bytes must never appear in logs:\n{logs}"
    );
    for line in key.pem.lines().filter(|l| !l.starts_with("-----")) {
        assert!(
            !logs.contains(line),
            "PEM body line must never appear in logs: {line}\n{logs}"
        );
    }
    assert!(
        !logs.contains(&jwt1),
        "the cached bearer JWT must never be logged"
    );
    assert!(
        !logs.contains(&jwt3),
        "the refreshed bearer JWT must never be logged"
    );
}

/// Startup config errors (Task 5): with env vars unset, `apns_smoke` must
/// print exactly which variables are missing and exit with code 2.
#[test]
fn apns_smoke_reports_missing_env_and_exits_2() {
    let bin = env!("CARGO_BIN_EXE_apns_smoke");

    // Nothing configured → all required variables named, exit 2.
    let out = Command::new(bin)
        .env_remove("APNS_ENV")
        .env_remove("APNS_TOPIC")
        .env_remove("APNS_KEY_PATH")
        .env_remove("APNS_KEY_ID")
        .env_remove("APNS_TEAM_ID")
        .output()
        .expect("spawn apns_smoke");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "missing config must exit 2; stderr: {stderr}"
    );
    for var in [
        "APNS_ENV",
        "APNS_TOPIC",
        "APNS_KEY_PATH",
        "APNS_KEY_ID",
        "APNS_TEAM_ID",
    ] {
        assert!(
            stderr.contains(var),
            "stderr must name missing {var}: {stderr}"
        );
    }

    // Only APNS_KEY_PATH unset → it is named; the configured ones are not.
    let out = Command::new(bin)
        .env("APNS_ENV", "sandbox")
        .env("APNS_TOPIC", "com.example.imessage-replica")
        .env("APNS_KEY_ID", "SOMEKEYID")
        .env("APNS_TEAM_ID", "SOMETEAMID")
        .env_remove("APNS_KEY_PATH")
        .output()
        .expect("spawn apns_smoke");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "missing config must exit 2; stderr: {stderr}"
    );
    assert!(
        stderr.contains("APNS_KEY_PATH"),
        "stderr must name the missing variable: {stderr}"
    );
    assert!(
        !stderr.contains("APNS_KEY_ID"),
        "stderr must name only the missing variables: {stderr}"
    );
    assert!(
        !stderr.contains("APNS_TEAM_ID"),
        "stderr must name only the missing variables: {stderr}"
    );
}
