use akort_proto::v1::ErrorClass;
use akort_provider_types::descriptor::{classify, rejects_credential};

use super::*;

fn signal(status: Option<u16>, tag: &str, message: &str) -> ProviderSignal {
    provider_signal(
        &Failure {
            source: "test",
            status,
            tag,
            message,
            retry_after_ms: None,
        },
        chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
    )
    .unwrap_or_else(|| panic!("no evidence in {status:?} {tag} {message}"))
}

#[test]
fn a_403_fails_the_turn_and_leaves_the_login_usable() {
    for (status, tag, message) in [
        (Some(403), "", "this model is not on your plan"),
        (Some(403), "PERMISSION_DENIED", "no access to the model"),
        (Some(403), "AuthError", "Unauthorized for this model"),
        (Some(403), "", "quota project is not set"),
        (None, "PERMISSION_DENIED", "caller may not use this model"),
        (Some(400), "PERMISSION_DENIED", ""),
    ] {
        let signal = signal(status, tag, message);
        assert!(!signal.credential_rejected, "{signal:?}");
        assert!(!rejects_credential(&signal), "{signal:?}");
        assert_eq!(signal.http_status, Some(403), "{signal:?}");
        assert_eq!(classify(&signal), ErrorClass::FatalConfig, "{signal:?}");
    }
    let unknown = signal(Some(403), "", "model_not_found");
    assert!(unknown.unknown_model && !rejects_credential(&unknown));
    assert_eq!(classify(&unknown), ErrorClass::FatalConfig);
}

#[test]
fn a_401_or_a_named_bad_login_still_rejects_it() {
    for (status, tag, message) in [
        (Some(401), "", "bad key"),
        (Some(401), "PERMISSION_DENIED", ""),
        (None, "UNAUTHENTICATED", ""),
        (Some(400), "invalid_api_key", ""),
        (None, "", "Invalid API key provided"),
    ] {
        let signal = signal(status, tag, message);
        assert!(rejects_credential(&signal), "{signal:?}");
        assert_eq!(classify(&signal), ErrorClass::FatalConfig, "{signal:?}");
    }
}

#[test]
fn a_denial_word_does_not_hide_a_rate_limit_or_an_outage() {
    assert_eq!(
        classify(&signal(Some(429), "PERMISSION_DENIED", "slow down")),
        ErrorClass::MicroRateLimit
    );
    assert_eq!(
        classify(&signal(Some(503), "PERMISSION_DENIED", "")),
        ErrorClass::ProviderOutage
    );
}
