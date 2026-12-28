use akort_daemon_kernel::login_files::{CandidateFolder, LoginFiles};
use akort_proto::upstream_identity::{IdentityStrength, LoginKeys, is_derived_identity};
use akort_providers::provider::{AuthImport, IdentityExtractor};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::json;

use crate::auth::{
    CANDIDATES, INVALID_JSON_OBJECT, LAYOUT, LOGIN_FILE, LoginAccount, MISSING_CREDENTIAL,
};

fn auth_files(bytes: &[u8]) -> LoginFiles {
    LoginFiles::new(vec![(LOGIN_FILE, bytes.to_vec().into())])
}

fn jwt_with_payload(payload: &serde_json::Value) -> String {
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
    let body = URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
    format!("{header}.{body}.sig")
}

#[test]
fn layout_and_candidates_match_opencode_xdg_paths() {
    assert_eq!(LAYOUT.folder, [".xdg", "data", "opencode"]);
    assert_eq!(LAYOUT.files.len(), 1);
    assert_eq!(LAYOUT.files[0].name, "auth.json");
    assert_eq!(LAYOUT.files[0].max_bytes, 1024 * 1024);
    assert_eq!(
        CANDIDATES,
        [
            CandidateFolder::Fixed(&[".local", "share", "opencode"]),
            CandidateFolder::Fixed(&[".config", "opencode"]),
        ]
    );
    assert!(LoginAccount.side_files().is_empty());
}

#[test]
fn api_entry_matches_client_shadow_parity_key() {
    let files = auth_files(br#"{"openai":{"type":"api","key":"k"}}"#);
    assert_eq!(LoginAccount.check(&files), Ok(()));
    let ids = LoginAccount.identify(&files, None).unwrap();
    let mut expected = LoginKeys::new("opencode");
    expected.add("key", Some("openai\0api\0k"));
    assert_eq!(ids, expected.into_vec());
    assert_eq!(ids.len(), 1);
    assert_eq!(ids[0].strength, IdentityStrength::ApiKey);
    assert!(is_derived_identity(&ids[0].key));
}

#[test]
fn wellknown_entry_produces_api_key_tier() {
    let files = auth_files(br#"{"corp":{"type":"wellknown","key":"wk-key","token":"wk-tok"}}"#);
    assert_eq!(LoginAccount.check(&files), Ok(()));
    let ids = LoginAccount.identify(&files, None).unwrap();
    let mut expected = LoginKeys::new("opencode");
    expected.add("key", Some("corp\0wellknown\0wk-key\0wk-tok"));
    assert_eq!(ids, expected.into_vec());
}

#[test]
fn oauth_variants_extract_expected_account_and_token_tiers() {
    let with_account_id = auth_files(
        br#"{"opencode":{"type":"oauth","access":"acc-1","refresh":"ref-1","expires":1700000000,"accountId":"acct-42","enterpriseUrl":"https://ent.example"}}"#,
    );
    assert_eq!(LoginAccount.check(&with_account_id), Ok(()));
    let ids = LoginAccount.identify(&with_account_id, None).unwrap();
    let mut expected = LoginKeys::new("opencode");
    expected.add("acct", Some("opencode\0acct\0acct-42"));
    expected.add("token", Some("opencode\0oauth\0ref-1"));
    assert_eq!(ids, expected.into_vec());

    let jwt_email = jwt_with_payload(&json!({"email": "Alice@Example.COM", "sub": "sub-1"}));
    let email_files = auth_files(
        json!({"openai": {"type": "oauth", "access": jwt_email, "refresh": "ref-2"}})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(LoginAccount.check(&email_files), Ok(()));
    let ids = LoginAccount.identify(&email_files, None).unwrap();
    let mut expected = LoginKeys::new("opencode");
    expected.add("acct", Some("openai\0email\0alice@example.com"));
    expected.add("token", Some("openai\0oauth\0ref-2"));
    assert_eq!(ids, expected.into_vec());

    let jwt_sub = jwt_with_payload(&json!({"sub": "user-99"}));
    let sub_files = auth_files(
        json!({"anthropic": {"type": "oauth", "access": jwt_sub}})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(LoginAccount.check(&sub_files), Ok(()));
    let ids = LoginAccount.identify(&sub_files, None).unwrap();
    let mut expected = LoginKeys::new("opencode");
    expected.add("acct", Some("anthropic\0sub\0user-99"));
    expected.add("token", Some(&format!("anthropic\0oauth\0{jwt_sub}")));
    assert_eq!(ids, expected.into_vec());

    let bare_oauth = auth_files(br#"{"github":{"type":"oauth","access":"opaque-access"}}"#);
    assert_eq!(LoginAccount.check(&bare_oauth), Ok(()));
    let ids = LoginAccount.identify(&bare_oauth, None).unwrap();
    let mut expected = LoginKeys::new("opencode");
    expected.add("token", Some("github\0oauth\0opaque-access"));
    assert_eq!(ids, expected.into_vec());
}

#[test]
fn oauth_access_refresh_keeps_account_identity_stable() {
    let before = auth_files(
        br#"{"opencode":{"type":"oauth","access":"acc-old","refresh":"ref-1","accountId":"acct-7"}}"#,
    );
    let after = auth_files(
        br#"{"opencode":{"type":"oauth","access":"acc-new","refresh":"ref-2","accountId":"acct-7"}}"#,
    );
    let ids_before = LoginAccount.identify(&before, None).unwrap();
    let ids_after = LoginAccount.identify(&after, None).unwrap();
    assert_eq!(ids_before[0], ids_after[0]);
    assert_eq!(ids_before[0].strength, IdentityStrength::Account);
    assert_ne!(ids_before[1], ids_after[1]);
    assert_eq!(ids_before[1].strength, IdentityStrength::Token);
}

#[test]
fn multi_provider_identity_is_key_order_invariant_and_ordered_strongest_first() {
    let first = auth_files(
        br#"{
            "zeta": {"type": "wellknown", "key": "zk", "token": "zt"},
            "openai": {"type": "api", "key": "ok"},
            "anthropic": {"type": "oauth", "access": "aa", "refresh": "ar", "accountId": "a1"}
        }"#,
    );
    let second = auth_files(
        br#"{
            "anthropic": {"type": "oauth", "refresh": "ar", "access": "aa", "accountId": "a1"},
            "openai": {"type": "api", "key": "ok"},
            "zeta": {"type": "wellknown", "token": "zt", "key": "zk"}
        }"#,
    );
    let ids_first = LoginAccount.identify(&first, None).unwrap();
    let ids_second = LoginAccount.identify(&second, None).unwrap();
    assert_eq!(ids_first, ids_second);

    let mut expected = LoginKeys::new("opencode");
    expected.add("acct", Some("anthropic\0acct\0a1"));
    expected.add("key", Some("openai\0api\0ok\x1fzeta\0wellknown\0zk\0zt"));
    expected.add("token", Some("anthropic\0oauth\0ar"));
    assert_eq!(ids_first, expected.into_vec());
    assert_eq!(
        ids_first.iter().map(|id| id.strength).collect::<Vec<_>>(),
        vec![
            IdentityStrength::Account,
            IdentityStrength::ApiKey,
            IdentityStrength::Token,
        ]
    );
}

#[test]
fn invalid_auth_files_are_rejected_without_leaking_secrets() {
    let secret = "sk-top-secret-value-987654";
    let missing_file = LoginFiles::new(Vec::new());
    assert_eq!(LoginAccount.check(&missing_file), Err(MISSING_CREDENTIAL));
    assert_eq!(LoginAccount.identify(&missing_file, None), Ok(Vec::new()));

    let invalid_json_cases = [
        format!("not-json-{secret}"),
        format!(r#"["{secret}"]"#),
        format!(r#""{secret}""#),
        "123".to_owned(),
        "null".to_owned(),
        format!(r#"{{"openai":{{"type":"api","key":"{secret}"}}}} trailing"#),
    ];
    for raw in &invalid_json_cases {
        let files = auth_files(raw.as_bytes());
        let err = LoginAccount.check(&files).unwrap_err();
        assert_eq!(err, INVALID_JSON_OBJECT, "{raw}");
        assert!(!err.contains(secret));
        assert_eq!(LoginAccount.identify(&files, None), Ok(Vec::new()));
    }

    let missing_cred_cases = [
        "{}".to_owned(),
        format!(r#"{{"apiKey":"{secret}"}}"#),
        format!(r#"{{"openai":{{"type":"unknown","key":"{secret}"}}}}"#),
        r#"{"openai":{"type":"api","key":"   "}}"#.to_owned(),
        r#"{"openai":{"type":"oauth","access":"","refresh":"  "}}"#.to_owned(),
        format!(r#"{{"openai":{{"type":"oauth","access":"{secret}","expires":"bad"}}}}"#),
        format!(r#"{{"openai":{{"type":"oauth","access":"{secret}","accountId":123}}}}"#),
        format!(r#"{{"openai":{{"type":"wellknown","key":"{secret}","token":"  "}}}}"#),
        format!(r#"{{"openai":{{"type":"wellknown","key":"","token":"{secret}"}}}}"#),
        format!(r#"{{"   ":{{"type":"api","key":"{secret}"}}}}"#),
    ];
    for raw in &missing_cred_cases {
        let files = auth_files(raw.as_bytes());
        let err = LoginAccount.check(&files).unwrap_err();
        assert_eq!(err, MISSING_CREDENTIAL, "{raw}");
        assert!(!err.contains(secret));
        assert_eq!(LoginAccount.identify(&files, None), Ok(Vec::new()));
    }
}
