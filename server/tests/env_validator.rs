//! The production registration validator is server-configured and never
//! contacts APNs. Token validity is learned when a push is sent.

use imessage_server::api::devices::{ConfiguredEnvValidator, TokenEnvValidator, TokenEnvVerdict};
use imessage_server::store::DeviceEnv;

#[tokio::test]
async fn configured_validator_accepts_only_configured_environment() {
    let validator = ConfiguredEnvValidator::new(DeviceEnv::Sandbox);

    assert_eq!(
        validator
            .validate("not-a-real-token", DeviceEnv::Sandbox)
            .await
            .expect("configured environment validation cannot fail"),
        TokenEnvVerdict::Valid
    );
    assert_eq!(
        validator
            .validate("not-a-real-token", DeviceEnv::Production)
            .await
            .expect("configured environment validation cannot fail"),
        TokenEnvVerdict::Mismatch
    );
}

#[tokio::test]
async fn configured_validator_performs_no_network_probe() {
    let validator = ConfiguredEnvValidator::new(DeviceEnv::Production);

    // An arbitrary token is accepted based only on APNS_ENV. This call has no
    // provider, client, or network dependency; token validity is send-time.
    assert_eq!(
        validator
            .validate("00000000-not-an-apns-token", DeviceEnv::Production)
            .await
            .expect("configured environment validation cannot fail"),
        TokenEnvVerdict::Valid
    );
}
