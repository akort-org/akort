use akort_accounts::upstream_identity::{IdentityStrength, LoginKeys, is_derived_identity};
use akort_daemon_kernel::login_files::{CandidateFolder, LoginFiles};
use akort_providers::provider::{AuthImport, IdentityExtractor};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::json;

use crate::auth::{
    CANDIDATES, INVALID_CREDENTIAL_ENTRY, INVALID_JSON_OBJECT, LAYOUT, LOGIN_FILE, LoginAccount,
    MISSING_CREDENTIAL, encode_parts,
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
    expected.add("key", Some("6:openai|3:api|1:k"));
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
    expected.add(
        "key",
        Some(&encode_parts(&["corp", "wellknown", "wk-key", "wk-tok"])),
    );
    assert_eq!(ids, expected.into_vec());
}

#[test]
fn oauth_variants_extract_expected_account_and_token_tiers() {
    let with_account_id = auth_files(
        br#"{"opencode":{"type":"oauth","access":"acc-1","refresh":"ref-1","expires":1700000000,"accountId":"acct-42","enterpriseUrl":"https://Ent.Example/"}}"#,
    );
    assert_eq!(LoginAccount.check(&with_account_id), Ok(()));
    let ids = LoginAccount.identify(&with_account_id, None).unwrap();
    let mut expected = LoginKeys::new("opencode");
    expected.add(
        "acct",
        Some(&encode_parts(&[
            "opencode",
            "https://ent.example",
            "acct",
            "acct-42",
        ])),
    );
    expected.add(
        "token",
        Some(&encode_parts(&[
            "opencode",
            "https://ent.example",
            "oauth",
            "ref-1",
        ])),
    );
    assert_eq!(ids, expected.into_vec());

    let jwt_email = jwt_with_payload(&json!({"email": "Alice@Example.COM", "sub": "sub-1"}));
    let email_files = auth_files(
        json!({"openai": {"type": "oauth", "access": jwt_email, "refresh": "ref-2", "expires": 1700000000}})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(LoginAccount.check(&email_files), Ok(()));
    let ids = LoginAccount.identify(&email_files, None).unwrap();
    let mut expected = LoginKeys::new("opencode");
    expected.add(
        "acct",
        Some(&encode_parts(&["openai", "", "email", "alice@example.com"])),
    );
    expected.add(
        "token",
        Some(&encode_parts(&["openai", "", "oauth", "ref-2"])),
    );
    assert_eq!(ids, expected.into_vec());

    let jwt_sub = jwt_with_payload(&json!({"sub": "user-99"}));
    let sub_files = auth_files(
        json!({"anthropic": {"type": "oauth", "access": jwt_sub, "refresh": "ref-3", "expires": 1700000000}})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(LoginAccount.check(&sub_files), Ok(()));
    let ids = LoginAccount.identify(&sub_files, None).unwrap();
    let mut expected = LoginKeys::new("opencode");
    expected.add(
        "acct",
        Some(&encode_parts(&["anthropic", "", "sub", "user-99"])),
    );
    expected.add(
        "token",
        Some(&encode_parts(&["anthropic", "", "oauth", "ref-3"])),
    );
    assert_eq!(ids, expected.into_vec());

    let opaque_oauth = auth_files(
        br#"{"github":{"type":"oauth","access":"opaque-access","refresh":"opaque-refresh","expires":1700000000}}"#,
    );
    assert_eq!(LoginAccount.check(&opaque_oauth), Ok(()));
    let ids = LoginAccount.identify(&opaque_oauth, None).unwrap();
    let mut expected = LoginKeys::new("opencode");
    expected.add(
        "token",
        Some(&encode_parts(&["github", "", "oauth", "opaque-refresh"])),
    );
    assert_eq!(ids, expected.into_vec());
}

#[test]
fn oauth_access_refresh_keeps_account_identity_stable() {
    let before = auth_files(
        br#"{"opencode":{"type":"oauth","access":"acc-old","refresh":"ref-1","expires":1700000000,"accountId":"acct-7"}}"#,
    );
    let after = auth_files(
        br#"{"opencode":{"type":"oauth","access":"acc-new","refresh":"ref-2","expires":1700003600,"accountId":"acct-7"}}"#,
    );
    let ids_before = LoginAccount.identify(&before, None).unwrap();
    let ids_after = LoginAccount.identify(&after, None).unwrap();
    assert_eq!(ids_before[0], ids_after[0]);
    assert_eq!(ids_before[0].strength, IdentityStrength::Account);
    assert_ne!(ids_before[1], ids_after[1]);
    assert_eq!(ids_before[1].strength, IdentityStrength::Token);
}

#[test]
fn overlapping_bundles_share_per_credential_identities() {
    let single = auth_files(
        br#"{"openai":{"type":"oauth","access":"acc-1","refresh":"ref-1","expires":1700000000,"accountId":"alice"}}"#,
    );
    let multi = auth_files(
        br#"{
            "openai":{"type":"oauth","access":"acc-2","refresh":"ref-2","expires":1700000000,"accountId":"alice"},
            "anthropic":{"type":"api","key":"sk-ant-k2"}
        }"#,
    );
    let ids_single = LoginAccount.identify(&single, None).unwrap();
    let ids_multi = LoginAccount.identify(&multi, None).unwrap();
    assert!(
        ids_single
            .iter()
            .any(|id| { id.strength == IdentityStrength::Account && ids_multi.contains(id) })
    );

    let api_only = auth_files(br#"{"anthropic":{"type":"api","key":"sk-ant-k2"}}"#);
    let ids_api = LoginAccount.identify(&api_only, None).unwrap();
    assert!(
        ids_api
            .iter()
            .any(|id| { id.strength == IdentityStrength::ApiKey && ids_multi.contains(id) })
    );

    let same_refresh = auth_files(
        br#"{
            "openai":{"type":"oauth","access":"acc-1","refresh":"ref-1","expires":1700000000},
            "zeta":{"type":"api","key":"sk-z"}
        }"#,
    );
    let ids_refresh = LoginAccount.identify(&same_refresh, None).unwrap();
    assert!(
        ids_single
            .iter()
            .any(|id| { id.strength == IdentityStrength::Token && ids_refresh.contains(id) })
    );
}

#[test]
fn enterprise_url_scopes_oauth_identities_and_normalizes_case_and_trailing_slash() {
    let ent_a = auth_files(
        br#"{"github":{"type":"oauth","access":"acc","refresh":"ref","expires":1700000000,"accountId":"alice","enterpriseUrl":"https://corp-a.example.com/"}}"#,
    );
    let ent_a_upper = auth_files(
        br#"{"github":{"type":"oauth","access":"acc","refresh":"ref","expires":1700000000,"accountId":"alice","enterpriseUrl":"HTTPS://CORP-A.EXAMPLE.COM"}}"#,
    );
    let ent_b = auth_files(
        br#"{"github":{"type":"oauth","access":"acc","refresh":"ref","expires":1700000000,"accountId":"alice","enterpriseUrl":"https://corp-b.example.com"}}"#,
    );
    let public = auth_files(
        br#"{"github":{"type":"oauth","access":"acc","refresh":"ref","expires":1700000000,"accountId":"alice"}}"#,
    );
    let ids_a = LoginAccount.identify(&ent_a, None).unwrap();
    let ids_a_upper = LoginAccount.identify(&ent_a_upper, None).unwrap();
    let ids_b = LoginAccount.identify(&ent_b, None).unwrap();
    let ids_public = LoginAccount.identify(&public, None).unwrap();
    assert_eq!(ids_a, ids_a_upper);
    assert_ne!(ids_a[0], ids_b[0]);
    assert_ne!(ids_a[1], ids_b[1]);
    assert_ne!(ids_a[0], ids_public[0]);
}

#[test]
fn enterprise_url_normalizes_scheme_and_authority_while_preserving_path_case() {
    let mixed = auth_files(
        br#"{"github":{"type":"oauth","access":"acc","refresh":"ref","expires":1700000000,"accountId":"alice","enterpriseUrl":"https://Ent.Example.COM/OrgA/"}}"#,
    );
    let normalized = auth_files(
        br#"{"github":{"type":"oauth","access":"acc","refresh":"ref","expires":1700000000,"accountId":"alice","enterpriseUrl":"https://ent.example.com/OrgA"}}"#,
    );
    let lower_path = auth_files(
        br#"{"github":{"type":"oauth","access":"acc","refresh":"ref","expires":1700000000,"accountId":"alice","enterpriseUrl":"https://ent.example.com/orga"}}"#,
    );
    let ids_mixed = LoginAccount.identify(&mixed, None).unwrap();
    let ids_normalized = LoginAccount.identify(&normalized, None).unwrap();
    let ids_lower_path = LoginAccount.identify(&lower_path, None).unwrap();
    assert_eq!(ids_mixed, ids_normalized);
    assert_ne!(ids_mixed[0], ids_lower_path[0]);
    assert_ne!(ids_mixed[1], ids_lower_path[1]);
}

#[test]
fn length_prefixed_encoding_prevents_delimiter_collisions() {
    assert_ne!(
        encode_parts(&["a|3:api", "b"]),
        encode_parts(&["a", "api|1:b"])
    );
    let first = auth_files(br#"{"a|3:api":{"type":"api","key":"b"}}"#);
    let second = auth_files(br#"{"a":{"type":"api","key":"api|1:b"}}"#);
    assert_ne!(
        LoginAccount.identify(&first, None).unwrap(),
        LoginAccount.identify(&second, None).unwrap()
    );
}

#[test]
fn multi_provider_identity_is_key_order_invariant_and_ordered_strongest_first() {
    let first = auth_files(
        br#"{
            "zeta": {"type": "wellknown", "key": "zk", "token": "zt"},
            "openai": {"type": "api", "key": "ok"},
            "anthropic": {"type": "oauth", "access": "aa", "refresh": "ar", "expires": 1700000000, "accountId": "a1"}
        }"#,
    );
    let second = auth_files(
        br#"{
            "anthropic": {"type": "oauth", "refresh": "ar", "access": "aa", "expires": 1700000000, "accountId": "a1"},
            "openai": {"type": "api", "key": "ok"},
            "zeta": {"type": "wellknown", "token": "zt", "key": "zk"}
        }"#,
    );
    let ids_first = LoginAccount.identify(&first, None).unwrap();
    let ids_second = LoginAccount.identify(&second, None).unwrap();
    assert_eq!(ids_first, ids_second);

    let mut expected = LoginKeys::new("opencode");
    expected.add(
        "acct",
        Some(&encode_parts(&["anthropic", "", "acct", "a1"])),
    );
    expected.add("key", Some(&encode_parts(&["openai", "api", "ok"])));
    expected.add(
        "key",
        Some(&encode_parts(&["zeta", "wellknown", "zk", "zt"])),
    );
    expected.add(
        "token",
        Some(&encode_parts(&["anthropic", "", "oauth", "ar"])),
    );
    assert_eq!(ids_first, expected.into_vec());
    assert_eq!(
        ids_first.iter().map(|id| id.strength).collect::<Vec<_>>(),
        vec![
            IdentityStrength::Account,
            IdentityStrength::ApiKey,
            IdentityStrength::ApiKey,
            IdentityStrength::Token,
        ]
    );
}

#[test]
fn invalid_auth_files_are_rejected_strictly_without_leaking_secrets() {
    let secret = "sk-top-secret-value-987654";
    let missing_file = LoginFiles::new(Vec::new());
    assert_eq!(LoginAccount.check(&missing_file), Err(MISSING_CREDENTIAL));
    assert_eq!(LoginAccount.identify(&missing_file, None), Ok(Vec::new()));

    let empty_obj = auth_files(b"{}");
    assert_eq!(LoginAccount.check(&empty_obj), Err(MISSING_CREDENTIAL));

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

    let invalid_entry_cases = [
        format!(r#"{{"apiKey":"{secret}"}}"#),
        format!(r#"{{"openai":{{"type":"unknown","key":"{secret}"}}}}"#),
        r#"{"openai":{"type":"api","key":"   "}}"#.to_owned(),
        r#"{"openai":{"type":"oauth","access":"","refresh":"  ","expires":1}}"#.to_owned(),
        format!(r#"{{"openai":{{"type":"oauth","access":"{secret}","expires":1700000000}}}}"#),
        format!(r#"{{"openai":{{"type":"oauth","access":"{secret}","refresh":"r"}}}}"#),
        format!(
            r#"{{"openai":{{"type":"oauth","access":"{secret}","refresh":"r","expires":"bad"}}}}"#
        ),
        format!(
            r#"{{"openai":{{"type":"oauth","access":"{secret}","refresh":"r","expires":1,"accountId":123}}}}"#
        ),
        format!(
            r#"{{"openai":{{"type":"oauth","access":"{secret}","refresh":"r","expires":1,"enterpriseUrl":true}}}}"#
        ),
        format!(r#"{{"openai":{{"type":"wellknown","key":"{secret}","token":"  "}}}}"#),
        format!(r#"{{"openai":{{"type":"wellknown","key":"","token":"{secret}"}}}}"#),
        format!(r#"{{"   ":{{"type":"api","key":"{secret}"}}}}"#),
        format!(r#"{{" openai":{{"type":"api","key":"{secret}"}}}}"#),
        format!(r#"{{"openai ":{{"type":"api","key":"{secret}"}}}}"#),
        format!(r#"{{"open\ncode":{{"type":"api","key":"{secret}"}}}}"#),
        format!(
            r#"{{"openai":{{"type":"api","key":"{secret}"}},"broken":{{"type":"oauth","access":"a"}}}}"#
        ),
    ];
    for raw in &invalid_entry_cases {
        let files = auth_files(raw.as_bytes());
        let err = LoginAccount.check(&files).unwrap_err();
        assert_eq!(err, INVALID_CREDENTIAL_ENTRY, "{raw}");
        assert!(!err.contains(secret));
        assert_eq!(LoginAccount.identify(&files, None), Ok(Vec::new()));
    }
}
