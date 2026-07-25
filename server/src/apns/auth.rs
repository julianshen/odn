//! APNs token-based provider authentication (spec §7.1, §13, §16.5
//! AC-SEC-3).
//!
//! The server authenticates to APNs with an ES256 provider JWT signed by the
//! `.p8` key downloaded from the Apple Developer portal. The JWT carries
//! `kid` = Key ID in the header and `iss` = Team ID, `iat` = now in the
//! claims, and is sent as `authorization: bearer <jwt>`.
//!
//! Two properties matter here:
//!
//! * **Refresh discipline (AC-SEC-3):** APNs accepts a provider JWT for up
//!   to 60 minutes. We cache one JWT and regenerate it once it reaches
//!   [`JWT_REFRESH_AFTER`] (50 minutes) — well inside the validity window,
//!   and never more often than needed (spec §7.1 documents a 20-minute floor
//!   between regenerations; caching until 50 satisfies it by construction).
//! * **Key hygiene (spec §13):** the `.p8` is a top-tier secret. It is read
//!   from disk once at startup, held in memory, and NEVER logged —
//!   [`ApnsSigningKey`] redacts its `Debug`/`Display`, and [`ApnsAuth`]
//!   redacts the cached bearer JWT in its own `Debug`.

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Serialize;

/// Regenerate the cached provider JWT once it reaches this age. APNs'
/// validity window is 60 minutes (spec §7.1); 50 keeps every token we send
/// comfortably inside it (AC-SEC-3).
const JWT_REFRESH_AFTER: Duration = Duration::from_secs(50 * 60);

/// Environment variable holding the filesystem path of the `.p8` key.
pub const ENV_KEY_PATH: &str = "APNS_KEY_PATH";
/// Environment variable holding the 10-character APNs Key ID.
pub const ENV_KEY_ID: &str = "APNS_KEY_ID";
/// Environment variable holding the 10-character Apple Team ID.
pub const ENV_TEAM_ID: &str = "APNS_TEAM_ID";

/// Time source seam (Task 5, AC-5.2): production uses [`SystemClock`];
/// integration tests inject an offset clock to age the JWT cache instantly
/// and deterministically. Not part of the stable public API.
pub trait Clock: Send + Sync {
    /// Current time as unix seconds; feeds the JWT `iat` claim.
    fn unix_secs(&self) -> u64;
    /// Current monotonic instant; feeds the cache-age check so wall-clock
    /// adjustments (NTP) cannot extend or shorten a token's real lifetime.
    fn instant(&self) -> Instant;
}

/// Production [`Clock`]: wall clock for `iat`, monotonic clock for aging.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn unix_secs(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since_epoch| since_epoch.as_secs())
            .unwrap_or(0)
    }

    fn instant(&self) -> Instant {
        Instant::now()
    }
}

/// The parsed `.p8` signing key (PKCS#8 PEM → ES256).
///
/// A top-tier secret (spec §13): held in memory for the process lifetime and
/// NEVER logged. `Debug` and `Display` print `<redacted>`; the key bytes
/// only ever leave this type inside jsonwebtoken's signer.
pub struct ApnsSigningKey(EncodingKey);

impl ApnsSigningKey {
    /// Parse a `.p8` file body. Apple's `.p8` files are PKCS#8 PEM
    /// (`-----BEGIN PRIVATE KEY-----`), which is exactly what
    /// [`EncodingKey::from_ec_pem`] accepts.
    fn from_p8_pem(pem: &[u8]) -> Result<Self, AuthError> {
        EncodingKey::from_ec_pem(pem)
            .map(Self)
            .map_err(AuthError::InvalidKey)
    }
}

impl fmt::Debug for ApnsSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApnsSigningKey(<redacted>)")
    }
}

impl fmt::Display for ApnsSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// A signed provider JWT plus the monotonic instant it was issued at.
struct CachedJwt {
    token: String,
    issued_at: Instant,
}

/// The token is a bearer credential — never print it.
impl fmt::Debug for CachedJwt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedJwt")
            .field("token", &"<redacted>")
            .field("issued_at", &self.issued_at)
            .finish()
    }
}

/// Errors from APNs provider authentication setup and JWT signing.
#[derive(Debug)]
pub enum AuthError {
    /// One or more required environment variables were unset (or empty).
    /// Carries exactly the missing variables so startup can say what to fix.
    MissingEnv(Vec<&'static str>),
    /// `APNS_KEY_PATH` could not be read from disk.
    KeyRead {
        path: PathBuf,
        source: std::io::Error,
    },
    /// The `.p8` contents were not a valid PKCS#8 P-256 private key.
    InvalidKey(jsonwebtoken::errors::Error),
    /// Signing the provider JWT failed.
    Sign(jsonwebtoken::errors::Error),
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuthError::MissingEnv(vars) => write!(
                f,
                "missing required APNs environment variables: {}",
                vars.join(", ")
            ),
            AuthError::KeyRead { path, source } => {
                write!(
                    f,
                    "could not read APNs .p8 key at {}: {source}",
                    path.display()
                )
            }
            AuthError::InvalidKey(_) => write!(
                f,
                "APNs .p8 key is not a valid PKCS#8 ES256 private key (expected \
                 -----BEGIN PRIVATE KEY-----)"
            ),
            AuthError::Sign(_) => write!(f, "failed to sign the APNs provider JWT"),
        }
    }
}

impl std::error::Error for AuthError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            AuthError::MissingEnv(_) => None,
            AuthError::KeyRead { source, .. } => Some(source),
            AuthError::InvalidKey(source) | AuthError::Sign(source) => Some(source),
        }
    }
}

/// APNs provider-token authenticator (spec §7.1).
///
/// Construct once at startup via [`ApnsAuth::from_env`]; call
/// [`ApnsAuth::provider_jwt`] whenever a bearer token is needed — it returns
/// the cached JWT and only re-signs once the cache reaches
/// [`JWT_REFRESH_AFTER`]. Thread-safe: the cache sits behind a `Mutex`, so
/// one `ApnsAuth` can be shared across the sender pool (Task 6).
pub struct ApnsAuth {
    key_id: String,
    team_id: String,
    signing_key: ApnsSigningKey,
    clock: Arc<dyn Clock>,
    cache: Mutex<Option<CachedJwt>>,
}

impl ApnsAuth {
    /// Build from the process environment. Requires `APNS_KEY_PATH`,
    /// `APNS_KEY_ID`, and `APNS_TEAM_ID`; returns
    /// [`AuthError::MissingEnv`] naming exactly the unset variables.
    pub fn from_env() -> Result<Self, AuthError> {
        let mut missing = Vec::new();
        let key_path = required_env(ENV_KEY_PATH, &mut missing);
        let key_id = required_env(ENV_KEY_ID, &mut missing);
        let team_id = required_env(ENV_TEAM_ID, &mut missing);
        if !missing.is_empty() {
            return Err(AuthError::MissingEnv(missing));
        }
        // All three are present when `missing` is empty.
        let key_path = PathBuf::from(key_path.expect("checked present"));
        let key_id = key_id.expect("checked present");
        let team_id = team_id.expect("checked present");
        let pem = std::fs::read(&key_path).map_err(|source| AuthError::KeyRead {
            path: key_path.clone(),
            source,
        })?;
        Self::new(&pem, key_id, team_id)
    }

    /// Build from an in-memory `.p8` body (e.g. fetched from a secret
    /// manager, spec §13) plus the Key ID and Team ID.
    pub fn new(
        key_pem: &[u8],
        key_id: impl Into<String>,
        team_id: impl Into<String>,
    ) -> Result<Self, AuthError> {
        Self::with_clock(key_pem, key_id, team_id, Arc::new(SystemClock))
    }

    fn with_clock(
        key_pem: &[u8],
        key_id: impl Into<String>,
        team_id: impl Into<String>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, AuthError> {
        let signing_key = ApnsSigningKey::from_p8_pem(key_pem)?;
        Ok(Self {
            key_id: key_id.into(),
            team_id: team_id.into(),
            signing_key,
            clock,
            cache: Mutex::new(None),
        })
    }

    /// Test-only seam (Task 5, AC-5.2): inject a [`Clock`] so integration
    /// tests can age the JWT cache without sleeping. Hidden from the public
    /// API; production code uses [`ApnsAuth::from_env`] / [`ApnsAuth::new`].
    #[doc(hidden)]
    pub fn with_clock_for_test(
        key_pem: &[u8],
        key_id: &str,
        team_id: &str,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, AuthError> {
        Self::with_clock(key_pem, key_id, team_id, clock)
    }

    /// The current provider JWT: the cached one while it is younger than
    /// [`JWT_REFRESH_AFTER`], otherwise a freshly signed one (which then
    /// becomes the cached one). Header `{alg: ES256, kid: key_id}`; claims
    /// `{iss: team_id, iat: now}` (spec §7.1).
    pub fn provider_jwt(&self) -> Result<String, AuthError> {
        let mut cache = self.cache.lock().expect("apns jwt cache poisoned");
        if let Some(cached) = cache.as_ref() {
            let age = self.clock.instant().duration_since(cached.issued_at);
            if age < JWT_REFRESH_AFTER {
                return Ok(cached.token.clone());
            }
        }
        let token = self.sign()?;
        *cache = Some(CachedJwt {
            token: token.clone(),
            issued_at: self.clock.instant(),
        });
        // `?self` is safe to log: ApnsAuth's Debug redacts the signing key
        // and the cached bearer token (AC-SEC-3, spec §13).
        tracing::debug!(auth = ?self, "apns provider jwt refreshed");
        Ok(token)
    }

    fn sign(&self) -> Result<String, AuthError> {
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(self.key_id.clone());
        let claims = ProviderClaims {
            iss: &self.team_id,
            iat: self.clock.unix_secs(),
        };
        jsonwebtoken::encode(&header, &claims, &self.signing_key.0).map_err(AuthError::Sign)
    }
}

/// Redacted: the signing key and the cached bearer JWT never appear.
impl fmt::Debug for ApnsAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApnsAuth")
            .field("key_id", &self.key_id)
            .field("team_id", &self.team_id)
            .field("signing_key", &self.signing_key)
            .field("cache", &"<redacted>")
            .finish()
    }
}

/// APNs provider-token claims (spec §7.1): issuer = Team ID, issued-at =
/// now. No `exp` — APNs enforces its own 60-minute validity window.
#[derive(Debug, Serialize)]
struct ProviderClaims<'a> {
    iss: &'a str,
    iat: u64,
}

/// Read one required environment variable; record it as missing when unset
/// or effectively empty (whitespace-only config is a config error too).
fn required_env(name: &'static str, missing: &mut Vec<&'static str>) -> Option<String> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Some(value),
        _ => {
            missing.push(name);
            None
        }
    }
}
